"""Check actual CLI requests, subprocesses and session recovery without model access."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
import threading

import pytest


@pytest.fixture
def runtime(tmp_path):
    binary = Path(os.environ.get('FREEHAND_BIN', 'rust/target/debug/freehand')).resolve()
    profile = tmp_path / 'profile'
    project = tmp_path / 'work'
    profile.mkdir()
    project.mkdir()
    calls = []
    replies = []

    class Provider(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            calls.append((self.path, json.loads(self.rfile.read(int(self.headers['content-length'])))))
            default = {'choices': [{'delta': {'content': 'done'}, 'finish_reason': 'stop'}]}
            reply = replies.pop(0) if replies else default
            status = reply if isinstance(reply, int) else 200
            body = b'' if status != 200 else f'data: {json.dumps(reply)}\n\ndata: [DONE]\n\n'.encode()
            self.send_response(status)
            self.send_header('Content-Type', 'text/event-stream')
            self.send_header('Retry-After', '0')
            self.send_header('Content-Length', str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    with ThreadingHTTPServer(('127.0.0.1', 0), Provider) as server:
        thread = threading.Thread(target=lambda: server.serve_forever(0.02), daemon=True)
        thread.start()
        base = f'http://127.0.0.1:{server.server_port}/v1'
        cfg = {'provider': 'openai-chat', 'api_base': base, 'auth': 'none', 'model': 'example',
               'model_catalog_url': None, 'unbounded_connection_retries': False}

        def run(*args, ok=True):
            (profile / 'config.json').write_text(json.dumps(cfg))
            env = {'HOME': str(tmp_path), 'FREEHAND_HOME': str(profile), 'PATH': os.environ['PATH'],
                   'FH_DEMO': 'visible', 'FH_HIDE': 'excluded', 'FH_EXTRA': 'unused'}
            result = subprocess.run([binary, *args, '-p', 'demo'], cwd=project, env=env,
                                    capture_output=True, timeout=15, text=True)
            assert (result.returncode == 0) == ok, result.stderr
            return result.stderr

        try:
            yield run, project, cfg, calls, replies
        finally:
            server.shutdown()
            thread.join()


def shell(command, usage=None):
    call = {'index': 0, 'id': 'example', 'type': 'function', 'function': {'name': 'bash',
            'arguments': json.dumps({'command': command, 'description': 'Check synthetic environment'})}}
    return {'choices': [{'delta': {'tool_calls': [call]}, 'finish_reason': 'tool_calls'}], 'usage': usage or {}}


@pytest.mark.parametrize('settings,error', [
    ({'request_max_retries': 0}, 503),
    ({'retry_budget_s': 0}, 503),
    ({'stream_max_retries': 0}, {'error': {'code': 'rate_limit_exceeded'}}),
    ({'stream_max_retries': 0}, 401),
    ({}, 400),
])
def test_no_unrequested_retries(runtime, settings, error):
    run, _, cfg, calls, replies = runtime
    cfg.update(settings)
    replies.append(error)
    run(ok=False)
    assert len(calls) == 1


def test_command_timeout_and_filtered_environment(runtime):
    run, project, cfg, calls, replies = runtime
    cfg.update(bash_timeout_s=1, shell_environment_policy={
        'include_only': ['fh_demo', 'FH_HI?E', 'PATH'], 'exclude': ['fh_hi*'], 'set': {'FH_FORCE': 'forced'}})
    replies.append(shell('printf "%s" "$FH_DEMO-$FH_HIDE-$FH_EXTRA-$FH_FORCE" > result; sleep 3; touch too_late'))
    run()
    assert (project / 'result').read_text() == 'visible---forced'
    assert not (project / 'too_late').exists()
    assert len(calls) == 2
    assert any('[killed after 1s timeout]' in item.get('content', '')
               for item in calls[1][1]['messages'] if item.get('role') == 'tool')


@pytest.mark.parametrize('usage', [{'cost': 0.25}, {}])
def test_session_cost_including_resume_and_missing_usage(runtime, usage):
    run, _, cfg, calls, replies = runtime
    cfg.update(max_cost_usd=0.25)
    replies.append(shell('true', usage))
    assert 'max_cost_usd' in run(ok=False)
    cfg.pop('max_cost_usd')
    assert 'max_cost_usd' in run('-c', ok=False)
    assert len(calls) == 1


def test_zero_cost_and_invalid_settings_make_no_request(runtime):
    run, _, cfg, calls, _ = runtime
    cfg.update(max_cost_usd=0)
    assert 'max_cost_usd' in run(ok=False)
    cfg.pop('max_cost_usd')
    cfg.update(shell_environment_policy={'inherit': 'invalid'})
    assert 'shell_environment_policy' in run(ok=False)
    assert not calls


def test_model_overrides_apply_on_wire_and_reset_on_switch(runtime):
    run, _, cfg, calls, _ = runtime
    cfg.update(model='deepseek-v4-pro', reasoning_effort='medium', max_output_tokens=1400,
               request_extra={'temperature': 0.3}, model_options={
                   'deepseek-v4-pro': {'reasoning_effort': 'max', 'max_output_tokens': 1234,
                                       'request_extra': {'temperature': 0.1}}})
    run()
    run('-c', '--model', 'deepseek-v4-flash')
    run('-c', '--model', 'deepseek-v4-pro', '--effort', 'none')
    first, second, third = [body for _, body in calls]
    assert first['thinking'] == {'type': 'enabled'}
    assert (first['temperature'], first['max_tokens'], first['reasoning_effort']) == (0.1, 1234, 'max')
    assert (second['temperature'], second['max_tokens'], second['reasoning_effort']) == (0.3, 1400, 'medium')
    assert third['thinking'] == {'type': 'disabled'} and 'reasoning_effort' not in third


def test_gateway_switch_preserves_history_and_scopes_protocol_fields(runtime):
    run, _, cfg, calls, replies = runtime
    base = cfg['api_base']
    cfg.update(model='gw-gpt-6.1', api_base='http://127.0.0.1:1/v1', service_tier='default',
               request_extra={'temperature': 0.3}, model_options={'gw-gpt-6.1': {'service_tier': 'priority'}},
               gateway={'api_base': base, 'accounts': {'gw-': 'a'}, 'anthropic_api_base': base + '/claude'})
    replies.append({'type': 'response.completed', 'response': {'output': [{'type': 'message', 'role': 'assistant',
                    'content': [{'type': 'output_text', 'text': 'first answer'}]}]}})
    run()
    run('-c', '--model', 'gw-gemini-3')
    replies.append({'type': 'message_stop'})
    run('-c', '--model', 'gw-claude-opus-5-5')
    assert [path for path, _ in calls] == ['/v1/responses', '/v1/chat/completions', '/v1/claude/v1/messages']
    first, second, third = [body for _, body in calls]
    assert first['model'] == 'gw/gpt-6.1@a' and first['service_tier'] == 'priority'
    assert 'temperature' not in first and 'service_tier' not in second
    assert second['temperature'] == 0.3 and 'first answer' in str(second['messages'])
    assert 'temperature' not in third and 'service_tier' not in third
    assert third['thinking'] == {'type': 'adaptive'} and third['output_config'] == {'effort': 'high'}
    assert 'first answer' in str(third['messages'])


def test_reserved_extra_fields_and_unsafe_gateway_are_rejected(runtime):
    run, _, cfg, calls, _ = runtime
    cfg.update(request_extra={'messages': []})
    assert 'request_extra' in run(ok=False)
    cfg.pop('request_extra')
    cfg.update(gateway={'api_base': 'http://example.invalid/v1'})
    assert 'Gateway' in run(ok=False)
    assert not calls


@pytest.mark.parametrize('missing', ['cost', 'meta'])
def test_older_session_without_expense_records_cannot_silently_reset_the_limit(runtime, missing):
    run, project, cfg, calls, replies = runtime
    cfg.update(max_cost_usd=1)
    replies.append({'choices': [{'delta': {'content': 'answer'}, 'finish_reason': 'stop'}], 'usage': {'cost': 0.1}})
    run()
    meta = next((project.parent / 'profile' / 'sessions').glob('*/.state/meta.json'))
    if missing == 'cost':
        data = json.loads(meta.read_text())
        data.pop('cost_usd')
        meta.write_text(json.dumps(data))
    else:
        meta.unlink()
    assert 'max_cost_usd' in run('-c', ok=False)
    assert len(calls) == 1
