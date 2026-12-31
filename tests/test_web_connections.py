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
            assert page.tab.locator('#outbox .queue-model').all_text_contents() == [
                'GPT-4.1', 'Other One', 'Other Two']
            page.tab.click('#outbox .queue-more')
            page.tab.locator('#outbox .queue-effort').first.click()
            page.tab.locator('.queue-levels button').first.click()
            page.wait_for('view.state.queued_messages[0].reasoning_effort === "low"')
            assert page.eval('modelNow()') == 'other-two'
            assert len(seen) == 1
            release.set()
            page.wait_for('!view.state.busy && view.waiting.length === 0')
            assert [(url, r['model']) for url, r in seen] == [
                ('/first/responses', 'gpt-4.1'), ('/first/responses', 'gpt-4.1'),
                ('/other/chat/completions', 'other-one'), ('/other/chat/completions', 'other-two')]
            assert seen[1][1]['reasoning']['effort'] == 'low'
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


def _profile(page):
    return json.loads((page.home / 'config.json').read_text())['connections']['current']


def _open_current(page):
    page.eval("void openSettings('account')")
    row = page.tab.locator('.model-conn[data-connection="current"]')
    row.wait_for(timeout=4000)
    if row.get_attribute('aria-expanded') == 'false':
        row.click()
    return row


def test_filtered_models_survive_all_mode_restart_and_manual_addition(page):
    _open_current(page)
    modes = page.tab.locator('.model-list-mode button')
    assert modes.first.get_attribute('aria-pressed') == 'true'
    modes.last.click()
    search = page.tab.locator('.model-list-tools input')
    search.fill('custom-fast')
    search.press('Enter')
    page.wait_for("view.models?.join() === 'gpt-4.1,custom-fast'")
    assert _profile(page)['models'] == ['gpt-4.1', 'custom-fast']
    assert page.tab.locator('.model-row[data-name="gpt-4.1"] .switch').is_disabled()
    modes.first.click()
    page.wait_for("view.models?.length > 2")
    assert 'models' not in _profile(page)
    page.restart()
    _open_current(page)
    modes.last.click()
    page.wait_for("view.models?.join() === 'gpt-4.1,custom-fast'")
    page.tab.locator('.model-row[data-name="custom-fast"] .switch').click()
    page.wait_for("view.models?.join() === 'gpt-4.1'")
    page.tab.keyboard.press('Escape')
    page.tab.click('#model')
    page.wait_for('!!document.querySelector(".pop.models [role=option]")')
    assert page.tab.locator('.pop.models [role=option]').count() == 1
    assert _profile(page)['models'] == ['gpt-4.1']


def test_connection_icon_keeps_custom_text_colour_and_auto_reset(page):
    row = _open_current(page)
    letters = page.tab.locator('.connection-icons input[type=text]')
    letters.fill('Я1')
    page.tab.locator('.icon-swatch').nth(1).click()
    page.wait_for("view.overview.connection_icons?.current?.color === '#7c3aed'")
    assert _profile(page)['icon'] == dict(text='Я1', color='#7c3aed')
    assert row.locator('.connection-glyph').text_content() == 'Я1'
    assert 'icon' not in _profile(page)['config']
    assert page.eval('''api('/api/workbench/connection', {operation:'icon',id:'current',
        icon:{text:'A',color:'not a colour'}}).then(()=>false,()=>true)''')
    page.restart()
    assert page.tab.locator('#model .connection-glyph').text_content(timeout=3000) == 'Я1'
    _open_current(page)
    page.tab.locator('.connection-icons .btn').click()
    page.wait_for('!view.overview.connection_icons.current')
    assert 'icon' not in _profile(page)
    assert not page.tab.locator('#model .connection-glyph').count()


def test_pending_chatgpt_signin_can_be_cancelled_without_adding_a_connection(page):
    page.eval("window.open = () => null; void openSettings('account', 'chatgpt')")
    page.tab.get_by_role('button', name='Sign in with ChatGPT', exact=True).last.click(timeout=5500)
    notice = page.tab.locator('.models-simple [role=status]').filter(has_text='Finish signing in')
    notice.wait_for(timeout=5000)
    assert page.eval('''api('/api/login', {service:'chatgpt'}).then(({signin}) =>
        signin.url === document.querySelector('.models-simple [role=status] a').href)''')
    notice.get_by_text('Cancel', exact=True).click()
    notice.wait_for(state='detached', timeout=5000)
    assert page.eval("api('/api/settings').then(d => d.signin.service === null)")
    assert not json.loads((page.home / 'config.json').read_text()).get('connections')


def test_duplicate_signin_completions_reuse_only_the_official_profile(page):
    for provider, auth in [('copilot', 'auto'), ('openai-responses', 'chatgpt')]:
        [first, second] = page.eval('''Promise.all([1,2].map(n => api('/api/workbench/connection', {
            name: 'Profile ' + n, reuse_signin: true,
            config: %s })))''' % json.dumps(dict(provider=provider, auth=auth)))
        assert first['id'] == second['id'] and first['id'] != 'current'
    assert len(json.loads((page.home / 'config.json').read_text())['connections']) == 3


def test_new_conversations_use_general_limits_including_zero_and_fractional_budgets(page):
    page.eval('void openSettings("defaults")')
    panel = page.tab.locator('.settings-more .more-settings')
    panel.locator('summary').click(timeout=5000)
    panel.get_by_label('Retry wait budget').fill('0.25')
    panel.get_by_label('Session cost limit').fill('0')
    panel.get_by_label('Request retries').fill('0')
    panel.get_by_label('Max model calls per task').fill('12')
    panel.get_by_label('Command timeout').fill('37')
    panel.get_by_label('Shell environment policy').fill('{"inherit":"core"}')
    panel.get_by_role('button', name='Save', exact=True).click()
    page.wait_for('api("/api/workbench/advanced").then(r=>r.values.retry_budget_s===0.25)')
    page.tab.keyboard.press('Escape')
    page.eval('setInput("test zero cost"); void send()')
    page.wait_for('!!view.session && !view.sending && !view.state.busy')
    sid = page.eval('view.session')
    config = json.loads((page.home / 'sessions' / sid / 'config.json').read_text())
    assert config['request_max_retries'] == config['max_cost_usd'] == 0
    assert config['max_turns'] == 12 and config['bash_timeout_s'] == 37
    assert config['shell_environment_policy'] == {'inherit': 'core'} and config['retry_budget_s'] == 0.25


def test_general_limits_do_not_replace_a_named_connection_with_flat_defaults(page):
    settings = page.home / 'config.json'
    profile = {'provider': 'openai-chat', 'model': 'example', 'api_base': 'http://127.0.0.1:1234/v1',
               'auth': 'none', 'stream_idle_timeout_ms': 7500, 'models': ['example', 'second'],
               'model_options': {'example': {'request_extra': {'temperature': 0.25}}}}
    settings.write_text(json.dumps({'active_connection': 'local', 'connections': {
        'local': {'name': 'Local', 'config': profile}}}))
    assert page.eval('api("/api/workbench/advanced").then(r=>r.values.stream_idle_timeout_ms)') == 7500
    for value in [3200, None]:
        body = {'values': {'max_cost_usd': 1, 'stream_idle_timeout_ms': value}}
        page.eval(f'api("/api/workbench/advanced", {json.dumps(body)})')
        if value is not None:
            profile['stream_idle_timeout_ms'] = value
        else:
            profile.pop('stream_idle_timeout_ms')
        saved = json.loads(settings.read_text())
        assert saved['connections']['local']['config'] == profile
        assert saved['max_cost_usd'] == 1


def test_gateway_protocol_editor_keeps_json_and_rejects_invalid_rules(page):
    _open_current(page)
    page.tab.get_by_text('Advanced settings', exact=True).first.click(timeout=5000)
    page.tab.get_by_text('Endpoint and authentication', exact=True).first.click(timeout=5000)
    raw = page.tab.get_by_label('Gateway (JSON)', exact=True)
    gw = dict(api_base='http://127.0.0.1:1/v1', model_providers={'private-*': 'openai-chat'})
    raw.fill(json.dumps(gw), timeout=5000)
    model = page.tab.get_by_label('Gateway model ID or prefix')
    api = page.tab.get_by_label('Gateway model protocol')
    model.fill('private-one')
    api.select_option('anthropic')
    gw['model_providers']['private-one'] = 'anthropic'
    assert json.loads(raw.input_value()) == gw
    page.tab.locator('.gateway-routes button').filter(has_text='private-*').click()
    assert api.input_value() == 'openai-chat'
    api.select_option('')
    del gw['model_providers']['private-*']
    assert json.loads(raw.input_value()) == gw
    page.tab.get_by_role('button', name='Save', exact=True).last.click(timeout=5000)
    page.wait_for('api("/api/workbench/advanced").then(r=>r.values.gateway?.model_providers?.["private-one"])')
    assert _profile(page)['config']['gateway'] == gw
    assert page.eval('''api("/api/workbench/advanced", {values:{gateway:{api_base:"http://127.0.0.1:1/v1",
        model_providers:{"*bad":"openai-chat"}}}}).then(()=>false,()=>true)''')
    assert _profile(page)['config']['gateway'] == gw


def test_live_gateway_switch_keeps_byok_bill_and_reply_image_out_of_model_input(page):
    import base64
    from pathlib import Path
    calls = []
    gif = 'R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw=='
    image = Path(page.project, 'plot.gif')
    image.write_bytes(base64.b64decode(gif))

    class Gateway(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
            calls.append((self.path, request))
            if self.path.endswith('/chat/completions'):
                delta = dict(content='Result: ![chart](plot.gif)')
                usage = dict(prompt_tokens=21, completion_tokens=7, cost=0.25, is_byok=True,
                             cost_details=dict(upstream_inference_cost=0.75))
                chunks = [json.dumps(dict(choices=[dict(delta=delta, finish_reason='stop')], usage=usage)), '[DONE]']
            else:
                msg = dict(type='message', role='assistant', content=[dict(type='output_text', text='Switched')])
                chunks = [json.dumps(dict(type='response.completed', response=dict(output=[msg])))]
            self.send_response(200)
            self.send_header('Content-Type', 'text/event-stream')
            self.end_headers()
            self.wfile.write(''.join(f'data: {s}\n\n' for s in chunks).encode())

    with ThreadingHTTPServer(('127.0.0.1', 0), Gateway) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            path = page.home / 'config.json'
            settings = json.loads(path.read_text())
            settings.update(model='team/Qwen3-Coder', gateway=dict(
                api_base=f'http://127.0.0.1:{server.server_port}/v1',
                model_providers={'private-*': 'openai-chat', 'private-best': 'openai-responses'}))
            path.write_text(json.dumps(settings))
            sid = page.eval('api("/api/sessions",{}).then(s=>s.id)')
            page.eval(f'openSession("{sid}")')
            page.eval("setInput('first'); void send()")
            page.wait_for('!view.state.busy && log.querySelector("img.md-img[src*=media]")?.naturalWidth === 1')
            folder = page.home / 'sessions' / sid
            meta = json.loads((folder / '.state/meta.json').read_text())
            assert meta['cost_known'] and meta['cost_usd'] == 1.0
            assert 'reply_images' in (folder / 'log/journal.jsonl').read_text()
            image.unlink()
            page.eval("chooseModel('private-best')")
            page.eval("setInput('second'); void send()")
            page.wait_for("!view.state.busy && log.innerText.includes('Switched')")
            assert [(p, r['model']) for p, r in calls] == [
                ('/v1/chat/completions', 'team/Qwen3-Coder'), ('/v1/responses', 'private-best')]
            history = json.dumps(calls[-1][1]['input'])
            assert 'plot.gif' in history and gif not in history and 'reply_images' not in history
            page.restart()
            page.eval(f'openSession("{sid}")')
            page.wait_for('log.querySelector("img.md-img[src*=media]")?.naturalWidth === 1')
        finally:
            server.shutdown()
