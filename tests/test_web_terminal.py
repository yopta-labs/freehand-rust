"""The screen used by the integrated shell; no external terminal or subprocess needed."""

import pytest


def test_terminal_resize_restores_scrollback_and_clipped_text_until_redrawn(page):
    assert page.eval(r'''(() => {
      const s = new FreehandTerminal.Screen(2, 20);
      s.write('1234567890123456789\r\n123456789界old\r\nabcdefghijklmn');
      s.resize(2, 10);
      const small = [s.text(true), s.runs().map(row => row.map(run => run.text).join('').trimEnd())];
      s.resize(2, 20);
      const restored = s.text(true);
      s.resize(2, 10);
      s.write('\rnew\x1b[K');
      s.resize(2, 20);
      return [...small, restored, s.text()];
    })()''') == ['1234567890\n123456789\nabcdefghij', ['1234567890', '123456789', 'abcdefghij'],
                  '1234567890123456789\n123456789界old\nabcdefghijklmn', '123456789界old\nnew']


@pytest.mark.parametrize('save,restore', [('7', '8'), ('[s', '[u'), ('[?1049h', '[?1049l')])
def test_terminal_saved_cursor_is_clamped_after_resize(page, save, restore):
    assert page.eval(r'''(() => {
      const s = new FreehandTerminal.Screen(8, 30);
      s.write('\x1b[8;30H\x1bSAVE');
      s.resize(3, 10);
      s.write('\x1bRESTOREx');
      return [s.x, s.y, s.text(), s.runs().flat().filter(r => r.cursor).length];
    })()'''.replace('SAVE', save).replace('RESTORE', restore)) == [9, 2, '\n\n         x', 1]


def test_terminal_wrap_survives_style_queries_and_combining_marks(page):
    assert page.eval(r'''(() => {
      const replies = [], s = new FreehandTerminal.Screen(3, 10, data => replies.push(data));
      s.write('0123456789\x1b[31m\x1b[6n\x1b[?25l\x1b[?25h');
      s.write('a\u0301' + 'b'.repeat(7) + '界\u0301');
      const node = document.createElement('div');
      FreehandTerminal.render(s, node);
      const atMargin = node.querySelector('.cursor').textContent;
      s.write('\x1b[0mz');
      const text = s.text();
      s.write('\u0301'.repeat(500));
      return [text, atMargin, replies, s.lines[2][0].ch.length, s.x];
    })()''') == ['0123456789\na\u0301bbbbbbb界\u0301\nz', '界\u0301', ['\x1b[1;10R'], 64, 1]


def test_terminal_wide_glyph_overwrite_erase_insert_delete(page):
    assert page.eval(r'''['X', '\x1b[X', '\x1b[P', '\x1b[@', '\x1b[1000000@'].map(edit => {
      const s = new FreehandTerminal.Screen(3, 10);
      s.write('a界bc\x1b[3G' + edit);
      return [s.text(), s.lines[0].length, s.lines[0].filter(c => c.ch === '').length];
    })''') == [['a Xbc', 10, 0], ['a  bc', 10, 0], ['a bc', 10, 0], ['a   bc', 10, 0], ['a', 10, 0]]
