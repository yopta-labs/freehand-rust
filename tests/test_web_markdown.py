"""Markdown in streamed replies and nested code examples."""
import json

import pytest


def test_preview_tracks_stream_and_copies_source_not_rendered_text(page):
    body = '# Chapter\n\n**needle**\n\n```md\n*literal*\n```'
    page.eval(r'''window.msg = el('div', 'say'); log.append(msg);
        Object.defineProperty(navigator, 'clipboard', {value:{writeText: async t => {window.copied = t}}});
        renderMarkdown(msg, '````m', true);''')
    page.eval(f'renderMarkdown(msg, {json.dumps("````Markdown" + chr(10) + body)}, true)')
    block = page.tab.locator('.say > .code').last
    assert block.locator('h1').inner_text() == 'Chapter'
    assert block.locator('.md-preview').count() == 1
    assert block.locator('.md-preview .code pre').inner_text() == '*literal*'
    assert page.eval('findTextRanges("needle").length') == 1
    block.locator('[data-md-view=source]').click(timeout=3000)
    body += '\n\n**later**'
    page.eval(f'renderMarkdown(msg, {json.dumps("````Markdown" + chr(10) + body + chr(10) + "````")})')
    assert block.locator(':scope > pre').is_visible()
    assert not block.locator('.md-preview').is_visible()
    assert page.eval('findTextRanges("needle").length') == 1
    block.locator('[data-md-view=preview]').click()
    assert block.locator('strong').last.inner_text() == 'later'
    block.locator(':scope > .code-bar [data-copy]').click()
    assert page.eval('window.copied') == body


def test_markdown_partial_table_edges_and_safe_link_labels(page):
    page.eval(r'''window.msg = el('div', 'say'); log.append(msg);
        renderMarkdown(msg, 'A | B\n:--- | ---:\n`a|b` | value\n| c | d |\n`not | a row`\n\n'
          + '[**More**](https://example.test/) [![alt](https://example.test/p)](https://example.test/q)\n\n'
          + '```md\n<img onerror=alert(1)> [no](javascript:alert)\n```');''')
    assert page.eval("[...msg.querySelectorAll('td')].map(n=>n.textContent)") == ['a|b', 'value', 'c', 'd']
    assert page.eval("msg.querySelector('a strong').textContent") == 'More'
    assert page.eval("msg.querySelectorAll('a.web-link').length") == 2
    assert not page.eval('!!msg.querySelector("a a, [onerror], [href^=javascript], .md-preview img")')


def test_preview_resolves_sibling_links_images_and_session_fallback(page):
    from pathlib import Path
    folder = Path(page.project) / 'docs'
    folder.mkdir()
    (folder / 'index.md').write_text('[Details](the%20notes.md#intro) ![Preview](demo.png)')
    (folder / 'the notes.md').write_text('# Sibling document')
    (folder.parent / 'the notes.md').write_text('# Wrong root')
    page.open_session()
    page.eval('previewFile(view.session, "docs/index.md")')
    page.wait_for('!!document.querySelector(".preview-markdown .file-open")')
    page.wait_for('!!document.querySelector(".preview-markdown [data-path]")')
    assert page.eval('document.querySelector(".preview-markdown [data-path]").dataset.path').endswith('/docs/demo.png')
    page.tab.locator('.preview-markdown .file-open').click(timeout=4000)
    page.wait_for('document.querySelector(".preview-markdown h1")?.textContent === "Sibling document"')
    sid = page.eval('view.session')
    (page.home / 'sessions' / sid / 'report.md').write_text('session report')
    assert page.eval('api(at("file-preview?path=report.md")).then(r=>r.text)') == 'session report'
    (folder.parent / 'report.md').write_text('project report')
    assert page.eval('api(at("file-preview?path=report.md")).then(r=>r.text)') == 'project report'


def test_paste_preserves_link_addresses_without_loading_clipboard_html(page):
    page.eval('''input.focus(); input.value = 'prefix: ';
        const clip = new DataTransfer();clip.setData('text/plain','One and Two');
        clip.setData('text/html','<a href="https://example.test/one"><b>One</b></a> and '
            + '<a href="javascript:alert()">Two</a><img src="/not-loaded" onerror="window.loaded=true">');
        input.dispatchEvent(new ClipboardEvent('paste',{cancelable:true,clipboardData:clip}))''')
    assert page.eval('input.value') == 'prefix: One (https://example.test/one) and Two'
    assert not page.eval('!!window.loaded')


def test_old_reply_images_keep_separate_versions_after_restart_and_in_export(page):
    import base64
    from pathlib import Path
    original = 'R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw=='
    changed = 'R0lGODlhAgABAIAAAAAAAP///ywAAAAAAgABAAACAgQKADs='
    path = Path(page.project, 'chart.gif')
    path.write_bytes(base64.b64decode(original))
    turn = [dict(kind='user', text='Plot'), dict(kind='assistant', text='![chart](chart.gif)'),
            dict(kind='turn_end', status='replied')]
    sid = page.create_session(turn)
    folder = page.home / 'sessions' / sid
    page.eval(f'openSession("{sid}")')
    page.wait_for('log.querySelector("img.md-img")?.naturalWidth === 1')
    path.write_bytes(base64.b64decode(changed))
    with (folder / 'log/journal.jsonl').open('a') as log:
        for item in turn:
            print(json.dumps(item), file=log)
    page.restart()
    page.eval(f'openSession("{sid}")')
    widths = '[...log.querySelectorAll("img.md-img")].map(i=>i.naturalWidth).join() === "1,2"'
    page.wait_for(widths)
    path.unlink()
    page.tab.reload()
    page.wait_for('typeof view !== "undefined" && !!view.state && ' + widths)
    html = page.eval('fetch(at("export"),{headers:freehandAuthHeaders()}).then(r=>r.text())')
    assert 'data:image/gif;base64,' + original in html
    assert 'data:image/gif;base64,' + changed in html
    assert json.loads((folder / 'transcript.json').read_text()) == []


@pytest.mark.parametrize('width,nested', [(1200, False), (390, False), (1200, True)])
def test_copy_toolbar_stays_inside_its_code_block(page, width, nested):
    page.set_viewport(width, 700)
    code = '\n'.join(f'x_{i} = {i}' for i in range(150))
    block = f'```python\n{code}\n```'
    expected = f'# Notes\n\n{block}' if nested else code
    if nested:
        block = f'````markdown\n{expected}\n````'
    text = 'Intro\n\n' + block + '\n\n' + 'After\n\n' * 55
    page.eval('''Object.defineProperty(navigator, 'clipboard', {value:{writeText: async t => {window.copied = t}}});
        drawHistory([{type:'user',n:0,text:'Example'}, {type:'assistant',text:TEXT},{type:'turn_end',status:'done'}]);
        new Promise(r => requestAnimationFrame(() => requestAnimationFrame(() => r(true))))'''
              .replace('TEXT', json.dumps(text)))
    bar = page.tab.locator('#log .say > .code > .code-bar').first
    page.eval('log.scrollTop = 850')
    assert abs(bar.evaluate('n => n.getBoundingClientRect().top - log.getBoundingClientRect().top')) <= 1
    button = bar.locator('[data-copy]')
    assert button.evaluate('''n => {const r = n.getBoundingClientRect();
        return n.contains(document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2));}''')
    button.click(timeout=3000)
    assert page.eval('copied') == expected
    page.eval('log.scrollTop = log.scrollHeight')
    assert bar.evaluate('n => n.getBoundingClientRect().bottom <= log.getBoundingClientRect().top')
    assert not page.exceptions
