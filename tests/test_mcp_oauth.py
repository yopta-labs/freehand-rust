"""Exercise the installed CLI against an ephemeral, offline protected resource."""
import base64
import hashlib
from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import secrets
import select
import subprocess
import threading
from urllib.error import HTTPError
from urllib.parse import parse_qs, urlencode, urlsplit
from urllib.request import urlopen

import pytest


@pytest.fixture
def resource():
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def reply(self, body, status=200):
            raw = json.dumps(body).encode() if body is not None else b""
            self.send_response(status)
            if status == 401:
                self.send_header('WWW-Authenticate', f'Bearer resource_metadata="{root}/resource"')
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

        def do_GET(self):
            if self.path == '/resource':
                return self.reply({'resource': root + '/mcp', 'authorization_servers': [root + '/tenant']})
            if self.path == '/.well-known/oauth-authorization-server/tenant':
                return self.reply({'issuer': root + '/tenant', 'authorization_endpoint': root + '/authorize',
                                   'token_endpoint': root + '/exchange', 'registration_endpoint': root + '/register',
                                   'code_challenge_methods_supported': ['S256']})
            self.reply({}, 401)

        def do_POST(self):
            raw = self.rfile.read(int(self.headers['Content-Length']))
            if self.path == '/register':
                server.redirect = json.loads(raw)['redirect_uris'][0]
                return self.reply({'client_id': 'example'})
            if self.path == '/exchange':
                fields = parse_qs(raw.decode())
                if fields['grant_type'] == ['authorization_code']:
                    digest = hashlib.sha256(fields['code_verifier'][0].encode()).digest()
                    valid = base64.urlsafe_b64encode(digest).rstrip(b'=').decode() == server.challenge
                    valid &= fields['redirect_uri'] == [server.redirect] and fields['code'] == [server.code]
                else:
                    valid = fields.get('refresh_token') == [server.refresh] and not server.refuse
                    server.rotations += 1
                if not valid or fields['resource'] != [root + '/mcp']:
                    return self.reply({'error': 'invalid_grant'}, 400)
                server.access, server.refresh = secrets.token_hex(), secrets.token_hex()
                return self.reply({'access_token': server.access, 'refresh_token': server.refresh, 'expires_in': 600})
            if not server.access or self.headers.get('Authorization') != 'Bearer ' + server.access:
                return self.reply({}, 401)
            msg = json.loads(raw)
            if 'id' not in msg:
                return self.reply(None, 202)
            result = {'protocolVersion': '2025-06-18', 'capabilities': {}, 'tools': [{'name': 'lookup'}]}
            self.reply({'jsonrpc': '2.0', 'id': msg['id'], 'result': result})

    server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    root = 'http://127.0.0.1:' + str(server.server_port)
    server.url = root + '/mcp'
    server.code = secrets.token_hex()
    server.access, server.refuse, server.rotations = None, False, 0
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield server
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


def authorize(resource, link):
    query = parse_qs(urlsplit(link).query)
    assert query['code_challenge_method'] == ['S256']
    resource.challenge = query['code_challenge'][0]
    redirect = query['redirect_uri'][0]
    assert redirect == resource.redirect
    return redirect + '?' + urlencode({'state': query['state'][0], 'code': resource.code})


def test_oauth_pkce_refresh_race_and_logout(tmp_path, resource):
    binary = Path(os.environ.get('FREEHAND_BIN', Path(__file__).parents[1] / 'rust/target/debug/freehand')).resolve()
    env = {'PATH': os.environ['PATH'], 'HOME': str(tmp_path), 'FREEHAND_HOME': str(tmp_path / 'profile'),
           'FREEHAND_MCP_AUTOLOGIN': '0'}

    def run(*args, ok=True):
        proc = subprocess.run([binary, 'mcp', *args], env=env, capture_output=True, timeout=15)
        assert (proc.returncode == 0) == ok
        if resource.access:
            assert not any(key.encode() in proc.stdout + proc.stderr for key in [resource.access, resource.refresh])
        return proc.stdout

    run('add', 'test', '--url', resource.url)
    run('tools', 'test', ok=False)
    session = {**env, 'FREEHAND_SESSION': str(tmp_path / 'session'), 'FREEHAND_MCP_AUTOLOGIN': '1'}
    attempt = subprocess.run([binary, 'mcp', 'tools', 'test'], env=session, capture_output=True, timeout=5)
    assert attempt.returncode != 0 and b'Settings' in attempt.stderr
    assert b'/authorize' not in attempt.stderr + attempt.stdout

    def login(cancel=False):
        cmd = [binary, 'mcp', 'login', 'test', '--no-open']
        with subprocess.Popen(cmd, env=env, stderr=subprocess.PIPE) as proc:
            try:
                assert select.select([proc.stderr], [], [], 10)[0]
                proc.stderr.readline()
                callback = authorize(resource, proc.stderr.readline().decode().strip())
                if cancel:
                    run('logout', 'test')
                    with pytest.raises(HTTPError) as err:
                        urlopen(callback, timeout=5)
                    assert err.value.code == 400
                    assert proc.wait(5) != 0
                else:
                    with urlopen(callback, timeout=5) as response:
                        assert response.status == 200
                    assert proc.wait(5) == 0
            finally:
                proc.kill()

    login(cancel=True)
    run('tools', 'test', ok=False)
    login()
    store = next((tmp_path / 'profile' / 'mcp-oauth').glob('*.json'))
    assert store.stat().st_mode & 0o077 == 0
    assert b'lookup' in run('tools', 'test')
    resource.access = secrets.token_hex()
    with ThreadPoolExecutor(4) as pool:
        assert all(b'lookup' in result for result in pool.map(lambda _: run('tools', 'test'), range(4)))
    assert resource.rotations == 1
    run('add', 'test', '--url', 'file:///unsupported', ok=False)
    run('add', 'test', '--url', resource.url, '--timeout', '15')
    assert b'lookup' in run('tools', 'test')
    run('add', 'test', '--url', resource.url, '--header', 'Authorization=manual')
    run('tools', 'test', ok=False)
    assert resource.rotations == 1
    run('add', 'test', '--url', resource.url)
    run('tools', 'test', ok=False)
    login()
    resource.access = secrets.token_hex()
    resource.refuse = True
    run('tools', 'test', ok=False)
    run('tools', 'test', ok=False)
    assert resource.rotations == 2
    run('logout', 'test')
    run('tools', 'test', ok=False)


def test_browser_signin_check_and_forget(page, resource):
    page.eval("window.open = () => null; void openSettings('mcp')")
    form = page.tab.locator('.mcp-form')
    form.locator('[name=name]').fill('remote')
    form.locator('[name=target]').fill(resource.url)
    assert not form.locator('[role=switch]').last.is_visible()
    form.locator('.ink').click()
    row = page.tab.locator('[data-server=remote]')
    row.get_by_role('button', name='Sign in', exact=True).click()
    link = row.locator('.mcp-login a').get_attribute('href', timeout=5000)
    callback = authorize(resource, link)
    with urlopen(callback, timeout=5) as response:
        assert response.status == 200
    row.locator('[data-state=signed_in]').wait_for(timeout=5000)
    row.get_by_text('Check', exact=True).click()
    row.locator('summary').wait_for(timeout=5000)
    assert row.locator('summary').inner_text() == 'lookup'
    row.get_by_text('Sign out', exact=True).click()
    row.locator('[data-state=configured]').wait_for(timeout=5000)
    assert not page.eval('api("/api/settings").then(s => s.mcp[0].signed_in)')
