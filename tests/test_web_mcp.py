"""Manage local tools in the browser without exposing saved connection values."""
import json
import os
import subprocess
from pathlib import Path
import secrets


def test_mcp_process_controls_edit_and_schema(page):
    script = Path(page.project, 'demo.py')
    script.write_text('''import json, sys, os
for line in sys.stdin:
    req = json.loads(line)
    if 'id' not in req: continue
    result = {'protocolVersion': '2025-06-18', 'capabilities': {}, 'tools': [
        {'name': 'demo', 'description': os.getcwd(), 'inputSchema': {'type': 'object'}}]}
    print(json.dumps({'jsonrpc':'2.0','id':req['id'],'result':result}),flush=True)
''')
    page.eval("void openSettings('mcp')")
    form = page.tab.locator('.mcp-form')
    form.locator('[name=name]').fill('local')
    form.locator('[name=target]').fill('python3 demo.py')
    private = secrets.token_hex()
    form.locator('[name=pairs]').fill('EXAMPLE=' + private)
    form.get_by_role('switch', name='Keep server running').click()
    form.locator('[name=idle]').fill('15')
    form.locator('.ink').click()
    row = page.tab.locator('[data-server=local]')
    row.locator('[data-state=stopped]').wait_for(timeout=5000)
    row.get_by_text('Check', exact=True).click()
    row.locator('summary').click(timeout=5000)
    assert 'object' in row.locator('pre').inner_text()
    assert str(Path(page.project).resolve()) in row.locator('details').inner_text()
    row.locator('[data-state=running]').wait_for(timeout=5000)
    before = row.locator('.mcp-info').inner_text().split('PID ')[1].split(' ')[0]
    binary = Path(os.environ.get('FREEHAND_BIN', Path(__file__).parents[1] / 'rust/target/debug/freehand')).resolve()
    status = json.loads(subprocess.check_output([binary, 'mcp', 'status', 'local'], cwd=page.project,
                        env={'PATH': os.environ['PATH'], 'FREEHAND_HOME': str(page.home)}, timeout=10))
    assert status['pid'] == int(before)
    assert status['rss_bytes'] > 0
    row.get_by_text('Restart', exact=True).click()
    page.wait_for(f'!document.querySelector(".mcp-info").textContent.includes("PID {before} ")')
    row.get_by_text('Stop', exact=True).click()
    row.locator('[data-state=stopped]').wait_for(timeout=5000)
    row.get_by_text('Edit', exact=True).click()
    form.locator('[name=timeout]').fill('42')
    form.locator('.ink').click()
    form.get_by_text('Add server', exact=True).wait_for(timeout=5000)
    cfg = json.loads((page.home / 'config.json').read_text())['mcp_servers']['local']
    assert cfg['timeout_s'] == 42 and cfg['idle_s'] == 15 and cfg['args'] == ['demo.py']
    assert cfg['env']['EXAMPLE'] == private
    assert private not in page.eval('api("/api/settings").then(JSON.stringify)')
    page.set_viewport(390, 844)
    page.wait_for('document.querySelector(".mcp-form").scrollWidth <= document.querySelector(".pane").clientWidth')
    row.get_by_text('Remove', exact=True).click()
    row.get_by_text('Remove', exact=True).click()
    row.wait_for(state='detached', timeout=5000)
