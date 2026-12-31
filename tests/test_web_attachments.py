"""Attachment sizes, desktop paths and browser-only text, without model calls."""


def test_large_desktop_text_uses_local_file_and_survives_draft(open_page):
    page = open_page('''window.freehandDesktop = {
      platform:'linux', onCommand(){}, inlineTextMaxBytes:200000, pathFor:file=>'/tmp/with spaces/'+file.name,
    }''')
    page.eval('''window.big=new File([], 'server.log', {type:'text/plain'});
        Object.defineProperty(big,'size',{value:80_000_000});
        big.text=()=>{throw new Error('must not read the file')};
        attach([big,big]);keepDraft();saveDrafts()''')
    assert page.eval('view.files') == [dict(name='server.log', size=80_000_000, path='/tmp/with spaces/server.log')]
    assert page.eval('!attachmentReads.length && !!document.querySelector("#thumbs .file-card")')
    assert page.eval('withFiles("inspect",view.files)') == 'inspect\n\n"/tmp/with spaces/server.log"'
    assert page.eval('recall("freehand.draftFiles", {})[draftKey()][0].path') == '/tmp/with spaces/server.log'
    page.eval('''const dt=new DataTransfer();
        dt.items.add(new File(['x'.repeat(200001)], 'above.txt'));
        dt.items.add(new File(['y'.repeat(200000)], 'exact.txt'));
        document.dispatchEvent(new DragEvent('drop', {dataTransfer:dt}))''')
    page.wait_for('view.files.length===3 && !attachmentReads.length')
    assert page.eval('view.files[1].path') == '/tmp/with spaces/above.txt'
    assert page.eval("view.files[2].text==='y'.repeat(200000)")


def test_large_browser_text_contents_survive_picker_and_fencing(page):
    page.open_session()
    page.eval('''window.payload = 'a`'.repeat(160000)+'```end';
        const drop=new DataTransfer();drop.items.add(new File([payload], 'large.md', {type:'text/markdown'}));
        $('file').files=drop.files;$('file').dispatchEvent(new Event('change'))''')
    page.wait_for('view.files.length===1 && !attachmentReads.length')
    assert page.eval('view.files[0].text===payload && !view.files[0].path')
    endpoint = "**/api/sessions/*/message"
    page.tab.route(endpoint, lambda route: route.fulfill(json={"result": "sent"}))
    with page.tab.expect_request(endpoint) as sent:
        page.eval('send()')
    text = sent.value.post_data_json["text"]
    assert text == "large.md:\n`````md\n" + "a`" * 160000 + "```end\n`````"


def test_browser_text_above_inline_budget_is_rejected_before_read(page):
    page.eval('''attach([{name:'large.log',type:'text/plain',size:16_000_001,
        text:()=>{throw new Error('should not read oversized file')}}])''')
    assert page.eval('!view.files.length && attachmentReads[0].error.includes("16.0 MB")')


def test_only_acknowledged_previews_are_released_when_leaving_a_chat(page):
    page.open_session()
    page.eval('''window.revoked=[]; const revoke=URL.revokeObjectURL;
        URL.revokeObjectURL=url=>{revoked.push(url);revoke(url)};
        window.addPicture=()=>attach([new File(['test'], 'demo.png', {type:'image/png'})]); addPicture()''')
    page.wait_for('view.images.length === 1 && !attachmentReads.length')
    page.eval('window.sent=view.images[0].url')
    page.tab.route('**/api/sessions/*/message', lambda route: route.fulfill(json={'result': 'sent'}))
    page.eval('send()')
    page.eval('addPicture()')
    page.wait_for('view.images.length === 1 && !attachmentReads.length')
    page.eval('window.unsent=view.images[0].url; window.oldId=view.session; clearSession()')
    assert page.eval('revoked.includes(sent) && !revoked.includes(unsent)')
    page.eval('openSession(oldId)')
    assert page.eval('view.images[0].url === unsent && !revoked.includes(unsent)')


def test_missing_file_url_is_not_replayed_to_responses(page):
    import json
    import threading
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

    received = []

    class Responses(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            received.append(json.loads(self.rfile.read(int(self.headers['Content-Length'])))['input'])
            output = [dict(type='message', role='assistant', content=[dict(type='output_text', text='Done')])]
            event = dict(type='response.completed', response=dict(output=output))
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
            data = json.loads(cfg.read_text(encoding='utf-8'))
            data.update(api_base=f'http://127.0.0.1:{server.server_port}/v1', mid_turn_steering=False)
            cfg.write_text(json.dumps(data), encoding='utf-8')
            url = (folder / 'images' / 'missing.png').as_uri()
            transcript = folder / 'transcript.json'
            old = dict(type='message', role='user', content=[dict(type='input_text', text='old'),
                                                            dict(type='input_image', image_url=url)])
            transcript.write_text(json.dumps(dict(items=[old])), encoding='utf-8')
            page.eval(f'openSession("{sid}")')
            page.eval("setInput('continue'); void send()")
            page.wait_for('!view.state.busy && view.state.model_calls === 1')
            assert len(received) == 1
            assert received[0][0]['content'] == old['content'][:1]
            assert received[0][-1]['content'][0]['text'] == 'continue'
            assert json.loads(transcript.read_text(encoding='utf-8'))['items'][0] == old
            assert page.tab.locator('.image-warning').count() == 1
            page.eval(f'openSession("{sid}")')
            assert page.tab.locator('.image-warning').count() == 1
        finally:
            server.shutdown()
