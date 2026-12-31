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


def test_few_heavy_turns_budget_the_first_paint_and_preserve_stream_and_search(page):
    page.eval(r'''window.heavyRows = Array.from({length: 12}, (_, n) => [
        {type:'user',text:'Question ' + n,n,at:1700000000+n},
        {type:'assistant',text:`**Result-${n}**\n\n` + 'Some long text. '.repeat(650)},
        {type:'turn_end',status:'done'}]).flat();
        drawHistory(heavyRows);window.lastReply=log.querySelector('.say:last-child')''')
    assert page.eval('log.querySelectorAll(".say").length <= 3 && fromBottom()<2')
    page.eval('view.stuck=false; log.scrollTop=0')
    page.wait_for('log.querySelector(".you + .say strong")?.textContent === "Result-0"')
    assert page.eval('lastReply.isConnected && log.querySelectorAll(".say").length < 6')
    page.eval('openFind(); $("findtext").value="Result-7"; findMatches()')
    page.wait_for('finder.ranges.length === 1')
    page.eval('closeFind(); toBottom()')
    page.wait_for('log.querySelectorAll(".say").length < 4 && fromBottom()<2')
    assert page.eval('lastReply.isConnected && view.sent.length === 12')
    page.eval('drawHistory(heavyRows.slice(0,-2), true); show({type:"text",delta:"still writing"})')
    page.eval('window.active=view.text.node; view.stuck=false; log.scrollTop=0')
    page.wait_for('log.querySelector(".you + .say strong")?.textContent === "Result-0"')
    assert page.eval('active.isConnected && view.text.node === active && view.text.raw === "still writing"')


def test_large_hidden_reasoning_and_repeated_summary_do_not_virtualize_short_history(page):
    page.eval('''drawHistory(Array.from({length: 16}, (_, n) => [
        {type:'user', text:'Test', n}, {type:'thought', text:'hidden'.repeat(2000)},
        {type:'assistant', text:'ok'}, {type:'turn_end',status:'done',summary:'copy'.repeat(2000)}]).flat())''')
    assert page.eval('!log.querySelector(".virtual-turn") && log.querySelectorAll(".say").length === 16')


def test_newly_streamed_long_replies_can_be_recycled_without_reloading(page):
    page.eval('''drawHistory([]);for(let n=0;n<10;n++) {
        show({type:'user',n,text:'Turn '+n});show({type:'text',delta:'**Live-'+n+'** '+'x'.repeat(7500)});
        show({type:'turn_end',status:'done'});
    }''')
    page.wait_for('log.querySelector(".virtual-turn[data-n=\\"0\\"]")')
    page.eval('view.stuck=false; log.scrollTop=0')
    page.wait_for('log.querySelector(".you + .say strong")?.textContent === "Live-0"')
    assert page.eval('view.sent.length === 10')
    assert page.eval('log.querySelector(".you + .say").dataset.raw.endsWith("x".repeat(7500))')


def test_streamed_tool_turn_replays_final_blocks_only_and_retains_timings(page):
    page.eval('''drawHistory([]);
        show({type:'user',n:0,text:'Run'});show({type:'text',delta:'Before'});
        show({type:'tool_start',name:'bash',args:{command:'printf test'}});
        show({type:'tool_output',delta:'transient'});
        show({type:'tool_end',ok:true,status:'ok',output:'test'});
        show({type:'text',delta:'After'});show({type:'block_end'});show({type:'text',delta:' tool'});
        show({type:'turn_end',status:'done',elapsed_s:1,
            timings:{requests:[{ok:true,ws:false,prepare_us:20,provider_us:100000}],tools:1,tools_us:5000}});
        for (let n=1;n<9;n++) {
            show({type:'user',n,text:'Turn '+n});show({type:'text',delta:'x'.repeat(8000)});
            show({type:'turn_end',status:'done'});
        }''')
    page.wait_for('log.querySelector(".virtual-turn[data-n=\\"0\\"]")')
    assert page.eval('log.querySelector(".virtual-turn").events.map(e=>e.type)') == [
        'user', 'assistant', 'tool', 'assistant', 'turn_end']
    page.eval('view.stuck=false; log.scrollTop=0')
    page.wait_for('!!log.querySelector(".say.final .timing")')
    assert page.eval('log.querySelector(".say.final").dataset.raw') == 'After tool'
    assert page.eval('log.querySelector(".tool-output").textContent') == 'test'
    assert page.eval('log.querySelector(".turn .say").dataset.raw') == 'Before'
    assert page.eval('!log.textContent.includes("transient") && view.sent.length === 9')


def test_replaying_older_page_does_not_replace_recording_or_recycle_steered_turn(page):
    page.eval('''drawHistory([]);show({type:'user',n:7,text:'new'});show({type:'text',delta:'A'});
        olderFragment([{type:'user',text:'earlier',n:0},{type:'assistant',text:'old'}],false);
        show({type:'text',delta:'B'});show({type:'turn_end',status:'done'})''')
    assert page.eval('log.querySelector(".you").events[1].text') == 'AB'
    page.eval('''show({type:'user',n:8,text:'next'});show({type:'text',delta:'Before'});
        show({type:'user',queued:true,live:true,text:'update'});show({type:'text',delta:'After'});
        show({type:'turn_end',status:'done'})''')
    assert page.eval('!log.querySelector(".you[data-n=\\"8\\"]").events && !!log.querySelector(".queued")')


def test_scoped_journal_search_seeks_old_turns_and_only_fetches_selected_output(page):
    events = []
    for n in range(256):
        events.extend([
            dict(kind='user', text='needle' if n == 122 else f'Turn {n}'),
            dict(kind='tool', name='bash', args={'command': 'echo needle' if n == 55 else 'echo'}, ok=True,
                 output='x' * 15625 + ('needle' if n in (33, 187) else '')),
            dict(kind='assistant', text='**Needle** in a haystack' if n == 0 else f'Reply {n}'),
            dict(kind='turn_end', status='replied'),
        ])
    sid = page.create_session(events)
    page.eval('''window.origFetch=fetch;window.outputs=0;window.pages=0;
        fetch=(...args)=>{const u=String(args[0]); if(u.includes('tool_output=')) outputs++;
          if(u.includes('history=window')) pages++; return origFetch(...args);}''')
    page.eval(f'openSession("{sid}")')
    page.tab.keyboard.press('Control+f')
    page.tab.select_option('#findscope', 'assistant')
    page.tab.fill('#findtext', 'needle in a haystack')
    page.wait_for("$('findcount').textContent === '1 of 1'")
    assert page.eval('finder.ranges[0].toString()') == 'Needle in a haystack'
    assert page.eval('outputs === 0 && pages <= 3 && log.querySelectorAll(".you").length < 60')
    page.tab.fill('#findtext', 'needle')
    for scope, total, n in [('chat', 2, 0), ('all', 5, 0), ('user', 1, 122), ('command', 1, 55), ('output', 2, 33)]:
        page.tab.select_option('#findscope', scope)
        page.wait_for(f"$('findcount').textContent === '1 of {total}' && finder.row?.dataset.n === '{n}'")
        assert page.eval('finder.ranges[0].toString().toLowerCase()') == 'needle'
        assert page.eval('outputs') == int(scope == 'output')
    page.tab.press('#findtext', 'Enter')
    page.wait_for("$('findcount').textContent === '2 of 2' && finder.row.dataset.n === '187'")
    assert page.eval('outputs === 2 && finder.ranges[0].toString() === "needle"')
    page.tab.press('#findtext', 'Escape')
    page.eval('toBottom()')
    page.wait_for('fromBottom()<3 && log.querySelectorAll(".you").length < 60')
    assert page.eval('log.querySelectorAll(TURN_ROWS).length === 256')
    page.eval("setInput('',0); for(let n=0;n<34;n++) backlogStep(true)")
    page.wait_for("input.value === 'Turn 222'")


def test_many_hits_keep_the_full_count_and_only_one_page_of_highlights(page):
    sid = page.create_session([dict(kind='user', text='example'),
                               dict(kind='assistant', text='ж' * 3101),
                               dict(kind='tool', name='bash', args={'command': 'example'}, output='ю' * 5000)])
    for query, n in [('ж', 3101), ('ю', 5000)]:
        if query == 'ж':
            page.eval("drawHistory([{type:'user',text:'example',n:0},{type:'assistant',text:'ж'.repeat(3101)}])")
        else:
            page.eval(f'openSession("{sid}")')
        page.eval(f"openFind(); $('findtext').value='{query}'; findMatches()")
        assert page.eval('finder.total') == n
        assert page.eval('finder.ranges.length') <= 200
        page.eval('stepMatch(-1)')
        assert page.eval('finder.ranges[finder.at].startOffset') == n - 1
        assert page.eval('finder.ranges.length') <= 200
        page.eval('closeFind()')


def test_global_search_replays_visible_text_and_refreshes_external_changes(page):
    import json
    import os

    sid = page.create_session([
        dict(kind='user', text='<context>hidden-header</context>\nTask'),
        dict(kind='user', text='secret-shared', context_only=True),
        dict(kind='tool', name='bash', output='hidden-tool'),
        dict(kind='user', text='queued detail', queued=True),
        dict(kind='assistant', text='İstanbul\nКод: "Файл" C:\\repo'),
        dict(kind='user', text='rolled-back'), dict(kind='rewind', users=1),
    ])
    directory = page.home / 'sessions' / sid
    journal = directory / 'log/journal.jsonl'

    def lines(term):
        query = json.dumps(term)
        hits = page.eval(f'api("/api/search?q="+encodeURIComponent({query})).then(x=>x.hits)')
        return [r['line'] for r in hits if r['id'] == sid]

    assert lines('кОд:') == lines('"файл"') == lines('C:\\repo') == ['Код: "Файл" C:\\repo']
    assert lines('queued detail') == ['queued detail']
    for term in ('hidden-header', 'hidden-tool', 'secret-shared', 'rolled-back', 'İstanbul\nКод'):
        assert not lines(term)
    with journal.open('a') as f:
        print(json.dumps(dict(kind='user', text='edited-A')), file=f)
    assert lines('edited-A') == ['edited-A']
    before = journal.stat()
    journal.write_bytes(journal.read_bytes().replace(b'edited-A', b'edited-B'))
    os.utime(journal, ns=(before.st_atime_ns, before.st_mtime_ns))
    assert lines('edited-B') == ['edited-B'] and not lines('edited-A')
    with journal.open('a') as f:
        print(json.dumps(dict(kind='rewind', users=1)), file=f)
    assert not lines('edited-B')
    path = directory / 'session.json'
    path.write_text(json.dumps({**json.loads(path.read_text()), 'title': 'New external title'}))
    assert lines('external title') == ['New external title']
    directory.rename(directory.with_name('.removed'))
    assert not lines('external title') and not lines('queued detail')


def test_cached_sidebar_reads_live_git_head_and_project_label(page):
    import json
    import subprocess

    def git(*args):
        subprocess.run(['git', *args], cwd=page.project, check=True, capture_output=True)

    git('init', '-q', '-b', 'original')
    git('-c', 'user.name=Demo', '-c', 'user.email=demo@example.org', 'commit', '--allow-empty', '-qm', 'init')
    sid = page.create_session([dict(kind='user', text='review this')])

    def state():
        return page.eval(f'api("/api/state").then(x=>x.sessions.find(s=>s.id==="{sid}"))')

    assert state()['branch'] == 'original'
    git('switch', '-qc', 'external')
    assert state()['branch'] == 'external'
    git('switch', '-q', '--detach')
    config = page.home / 'config.json'
    config.write_text(json.dumps({**json.loads(config.read_text()), 'project_names': {page.project: 'Renamed'}}))
    assert state()['branch'] == '' and state()['project'] == 'Renamed'
    assert page.eval('api("/api/search?q=Renamed").then(x=>x.hits[0].id)') == sid
