"""Large local transcripts; no remote provider or physical microphone required."""


def test_virtualized_turns_remount_search_and_return_to_latest(page):
    page.eval("""window.historyRows = Array.from({length: 320}, (_, n) => [
        {type:'user',text:'Question ' + n,n,at:1700000000+n},
        {type:'assistant',text:'**Answer** ' + n}, {type:'turn_end',status:'done'}]).flat();
        drawHistory(historyRows)""")
    page.wait_for("log.querySelectorAll('.virtual-turn').length > 200")
    assert page.eval("log.querySelectorAll('.say').length < 60 && fromBottom()<2")
    page.eval("view.stuck=false; log.scrollTop=0")
    page.wait_for("log.querySelector('.you[data-n=\"0\"] + .say')?.textContent.includes('Answer 0')")
    assert page.eval("view.sent.length") == 320
    page.tab.keyboard.press('Control+f')
    assert page.eval("!$('findbar').hidden")
    page.eval("$('findtext').value='Answer 173'; findMatches()")
    assert page.eval("finder.ranges.length === 1 && $('findcount').textContent === '1 of 1'")
    page.eval("closeFind(); toBottom()")
    page.wait_for("log.querySelectorAll('.say').length < 60 && fromBottom()<2")
    assert page.eval("log.querySelector('.say:last-child p').textContent") == 'Answer 319'
    assert page.eval("view.sent.length") == 320


def test_large_tool_output_lazy_open_search_and_reopen(page):
    body = 'a' * 8192 + ' <img onerror=alert()> needle'
    sid = page.create_session([
        dict(kind='user', text='test'),
        dict(kind='tool', name='bash', args={'command': 'example'}, output=body),
        dict(kind='assistant', text='ok'), dict(kind='turn_end', status='replied'),
    ])
    page.eval("""window.origFetch=fetch;window.outputCalls=0;
        fetch=(...args)=>{if(String(args[0]).includes('tool_output=')) outputCalls++; return origFetch(...args);} """)
    page.eval(f'openSession("{sid}")')
    assert page.eval("!outputCalls && !log.querySelector('.tool-output').textContent")
    page.eval("log.querySelectorAll('details').forEach(node=>node.open=true)")
    page.wait_for("log.querySelector('.tool-output').textContent.includes('needle')")
    assert page.eval("log.querySelector('.tool-output').textContent") == body
    assert page.eval("!log.querySelector('.tool-output img') && outputCalls === 1")
    page.eval("log.querySelector('.step').open=false; log.querySelector('.step').open=true")
    page.eval("new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)))")
    assert page.eval('outputCalls') == 1
    page.eval(f'clearSession(); openSession("{sid}")')
    page.eval("openFind(); $('findtext').value='needle'; findMatches()")
    page.wait_for("finder.ranges.length === 1 && log.querySelector('.step').open")
    assert page.eval('outputCalls') == 2


def test_large_markdown_reuses_only_stable_blocks_and_bounds_highlighting(page):
    page.eval(r"""window.big=el('div','say'); log.append(big);
        window.source='```js\nconst x = "<&";\n```\n\n'+'Paragraph.\n\n'.repeat(850)+'end';
        renderMarkdown(big,source,true);window.previous=big.querySelector('p');
        window.codeNode=big.querySelector('.code');renderMarkdown(big,source+'ing', true)""")
    assert page.eval("previous === big.querySelector('p') && codeNode === big.querySelector('.code')")
    assert page.eval("big.innerHTML === sayNode(source+'ing').innerHTML.replace(/^.*?<\\/button>/s,'')")
    page.eval("clearHighlights(); highlight('const x = 1','js'); highlight('const x = 1','js')")
    assert page.eval('highlightCache.size') == 1
    page.eval("for(let i=0;i<370;i++) highlight('const s = ' + i + 'a'.repeat(4000), 'js')")
    assert page.eval('highlightCache.size <= 256 && highlightSize <= HIGHLIGHT_BUDGET')
    assert page.eval("!highlight('<img>', 'js').includes('<img>')")
    page.eval('clearSession()')
    assert page.eval('highlightCache.size === 0 && highlightSize === 0')


def test_million_token_history_budget(page):
    # Four million ASCII characters of tool output, using the core's 4 bytes/token estimate.
    events = []
    for i in range(256):
        events.extend([
            dict(kind='user', text=f'Turn {i}', ts=1700000000 + i),
            dict(kind='tool', name='bash', args={'command': f'example {i}'}, output='x' * 15625, ok=True),
            dict(kind='assistant', text='```js\nconst x = 1;\n```\n\n' + f'Reply {i}'),
            dict(kind='turn_end', status='replied'),
        ])
    sid = page.create_session(events)
    page.eval(f'performance.clearResourceTimings(); openSession("{sid}")')
    assert page.eval('loadThrough(0)')
    page.wait_for("log.querySelectorAll('.virtual-turn').length>180")
    assert page.eval("view.sent.length===256 && log.querySelectorAll('.tool-output').length < 76")
    stats = page.eval("""({nodes:log.querySelectorAll('*').length,
        bytes:performance.getEntriesByType('resource').filter(r=>r.name.includes('?history='))
          .reduce((a,r)=>a+r.decodedBodySize,0)})""")
    print('Million-token history:', stats)
    assert 0 < stats['bytes'] < 500_000
    assert stats['nodes'] < 4000
    page.eval(f'clearSession(); openSession("{sid}")')
    assert page.eval("!log.querySelector('.virtual-turn') && view.sent.length === 32")
    assert page.eval("log.querySelector('.you').dataset.n === '224'")


def test_activity_uses_saved_outcome_but_usage_includes_headless_sessions(page):
    import json
    ui = page.create_session()
    headless = page.create_session()
    root = page.home / 'sessions'
    for filename in ['config.json', 'session.json']:
        path = root / headless / filename
        path.write_text(json.dumps({**json.loads(path.read_text()), 'interactive': False, 'web': False}))
    (root / ui / '.state/workbench.json').write_text(json.dumps({'outcome': 'error', 'summary': 'example failure'}))
    tasks = page.eval('api("/api/workbench/tasks").then(r=>r.items)')
    assert [(row['id'], row['status'], row['summary']) for row in tasks] == [(ui, 'error', 'example failure')]
    assert set(page.eval('api("/api/workbench/usage").then(r=>r.items.map(s=>s.id))')) == {ui, headless}


def test_preview_of_large_file_is_bounded(page):
    from pathlib import Path
    with (Path(page.project) / 'large.txt').open('wb') as f:
        f.write(b'preview')
        f.truncate(128 * 1024 * 1024)
    page.open_session()
    assert page.eval('''api(at('file-preview?path=large.txt')).then(r=>
        [r.text.length,r.text.startsWith('preview'),r.cut,r.size])''') == [256000, True, True, 128 * 1024 * 1024]
