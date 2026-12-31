"""Timings are observations of local requests, not reconstructed model timings."""

import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import threading
import time


def test_timings_survive_journal_replay_and_measure_real_sse_and_bash(page):
    requests = []

    class Responses(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            requests.append(json.loads(self.rfile.read(int(self.headers['Content-Length']))))
            self.send_response(200)
            self.send_header('Content-Type', 'text/event-stream')
            self.end_headers()

            def send(event):
                self.wfile.write(f'data: {json.dumps(event)}\n\n'.encode())
                self.wfile.flush()

            send(dict(type='response.created'))
            send(dict(type='response.output_text.delta', delta=''))
            usage = dict(input_tokens=128, output_tokens=7)
            if len(requests) == 1:
                item = dict(type='function_call', call_id='once', name='bash',
                            arguments=json.dumps(dict(command='sleep 0.06; printf ok')))
            else:
                time.sleep(.075)
                send(dict(type='response.output_text.delta', delta='Measured'))
                time.sleep(.04)
                usage['input_tokens_details'] = dict(cached_tokens=96)
                item = dict(type='message', role='assistant', content=[dict(type='output_text', text='Measured')])
            send(dict(type='response.completed', response=dict(output=[item], usage=usage)))

    with ThreadingHTTPServer(('127.0.0.1', 0), Responses) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            sid = page.create_session()
            folder = page.home / 'sessions' / sid
            cfg = folder / 'config.json'
            settings = json.loads(cfg.read_text())
            settings.update(api_base=f'http://127.0.0.1:{server.server_port}/v1', mid_turn_steering=False)
            cfg.write_text(json.dumps(settings))
            page.eval(f'openSession("{sid}")')
            page.eval("setInput('Run locally'); void send()")
            page.wait_for('!view.state.busy && !!log.querySelector(".foot .timing")')
            records = [json.loads(row) for row in (folder / 'log/journal.jsonl').read_text().splitlines()]
            end = next(row for row in records if row['kind'] == 'turn_end')
            stats = end['timings']
            assert len(stats['requests']) == len(requests) == 2
            assert all(f'"{key}":' not in json.dumps(requests) for key in ('timings', 'ttft_us', 'headers_us'))
            assert 'printf' not in json.dumps(stats)
            assert stats['tools'] == 1 and stats['tools_us'] >= 55000
            first, second = stats['requests']
            assert first['ttft_us'] is None and first['cached_tokens'] is None
            assert second['ttft_us'] >= 65000 and second['headers_us'] <= second['ttft_us']
            assert second['provider_us'] >= second['ttft_us']
            assert second['cached_tokens'] == 96 and second['input_tokens'] == 128
            spent = stats['tools_us'] + sum(r['prepare_us'] + r['provider_us'] for r in stats['requests'])
            assert spent <= end['elapsed_s'] * 1000000
            for replay in (False, True):
                if replay:
                    page.eval(f'openSession("{sid}")')
                page.tab.locator('.foot .timing').click()
                rows = page.tab.locator('.request-time')
                assert rows.count() == 2
                assert rows.nth(0).locator('dd').last.text_content() == '—'
                assert rows.nth(1).locator('dd').last.text_content() == '96 / 128 · 75.00%'
                assert 'Tool execution × 1' in page.tab.locator('.breakdown').inner_text()
                page.tab.keyboard.press('Escape')
            assert len(requests) == 2
        finally:
            server.shutdown()


def test_turn_performance_localized_fallback_and_legacy_turns(page):
    page.eval('''drawHistory([{type:'user',text:'Hi',n:0},{type:'assistant',text:'Hello'},
        {type:'turn_end',status:'done'}])''')
    assert not page.eval('!!log.querySelector(".timing")')
    page.eval('''show({type:'user',text:'Another',n:1});
        const sample={ws:true,ok:false,prepare_us:6000,provider_us:200000,headers_us:null,ttft_us:null};
        show({type:'turn_end',status:'error',summary:'No connection',elapsed_s:1.75,
            timings:{requests:[sample,{...sample,ws:false,ok:true,compaction:true,input_tokens:12,output_tokens:1,
                headers_us:100000,ttft_us:150000,cached_tokens:0}],tools:0,tools_us:0}})''')
    page.eval("freehandLanguage('ru')")
    page.tab.locator('.receipt .timing').click()
    page.wait_for('$("dialog").innerText.includes("Время и токены")')
    text = page.tab.locator('.time-list').inner_text()
    assert 'Сжатие' in text and 'Ошибка' in text and '0 / 12 · 0.00%' in text
    assert 'NaN' not in text and 'WebSocket' in text and 'HTTP' in text
    page.tab.set_viewport_size(dict(width=375, height=670))
    assert page.eval('$("dialog").scrollWidth <= $("dialog").clientWidth')


def test_user_time_for_live_updates_and_history_without_borrowing_previous_clock(page):
    page.open_session()
    page.eval('''drawHistory([{type:'user',text:'Question',n:0,at:1700000500, sent_at:1700000000},
        {type:'user',queued:true,text:'Extra',at:1700000502},
        {type:'turn_end',status:'done'}, {type:'user',text:'Legacy',n:1}])''')
    times = page.tab.locator('.you .acts time')
    assert times.evaluate_all('nodes => nodes.map(n => Date.parse(n.dateTime))') == [1700000000000, 1700000502000]
    assert times.first.get_attribute('title') == page.eval('new Date(1700000000000).toLocaleString()')
    page.tab.locator('.you').first.hover()
    page.wait_for('getComputedStyle(log.querySelector(".you .acts")).opacity === "1"')
    times.first.hover()
    assert page.eval('log.querySelector(".you").matches(":hover")')
    page.eval('show({type:"user",n:2,text:"Now"})')
    assert times.count() == 3
    assert times.last.text_content() == page.eval('clockTime(view.clock)')
    assert not page.exceptions
