"""Markdown in streamed replies and nested code examples."""
import json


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
