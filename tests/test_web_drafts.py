"""Draft recovery across windows, navigation and slow local service requests."""

import json
from pathlib import Path
import subprocess

import pytest

from browser_ui import BrowserPage


def flush(page):
    assert page.eval('saveDrafts(); freehandStorage.flush()')


def another_window(page):
    other = BrowserPage(page.tab.context.new_page(), page.home, page.project)
    other.navigate(page.tab.url)
    other.wait_for('view.stream?.readyState === 1')
    return other


def attach_pair(page, name):
    page.eval(f'''document.createElement('canvas').toBlob(blob => attach([
        new File(['{name}'], '{name}.txt', {{type:'text/plain'}}),
        new File([blob], '{name}.png', {{type:'image/png'}})]))''')
    page.wait_for(f'view.images.some(i => i.name === "{name}.png") && !attachmentReads.length')


def composer(page):
    return page.eval('[input.value, view.files.map(f => f.text), view.images.map(i => i.name)]')


@pytest.mark.parametrize('change', ['clear', 'replace', 'attachments', 'local-edit'])
def test_other_window_updates_on_reopen_not_while_editing(page, change):
    page.open_session()
    sid = page.eval('view.session')
    page.tab.locator('#input').fill('original')
    attach_pair(page, 'first')
    flush(page)
    other = another_window(page)
    assert composer(other) == ['original', ['first'], ['first.png']]
    if change == 'local-edit':
        page.eval('setInput("still editing"); grow(); clearTimeout(draftTimer)')
    text = {'clear': '', 'attachments': 'original'}.get(change, 'replacement')
    other.tab.locator('#input').fill(text)
    other.tab.locator('#thumbs .file button').click()
    other.tab.locator('#thumbs .image-remove').click()
    if change != 'clear':
        attach_pair(other, 'next')
    flush(other)
    other.tab.close()
    expected = 'undefined' if change == 'clear' else '"next.png"'
    page.wait_for(f'recall("freehand.draftImages", {{}})["{sid}"]?.[0].name === {expected}')
    local = 'still editing' if change == 'local-edit' else 'original'
    assert composer(page) == [local, ['first'], ['first.png']]
    page.eval(f'openSession("{page.create_session()}")')
    page.eval(f'openSession("{sid}")')
    if change == 'clear':
        assert composer(page) == ['', [], []]
    else:
        assert composer(page) == [local if change == 'local-edit' else text, ['next'], ['next.png']]
        assert page.eval('view.images[0].url.startsWith("data:image/png;base64,")')
    flush(page)
    stored = page.eval('api("/api/workbench/state")')
    assert json.loads(stored['freehand.drafts']).get(sid, '') == composer(page)[0]


def test_reloading_existing_chat_preserves_the_project_start_draft(page):
    page.tab.locator('#input').fill('for a new conversation')
    attach_pair(page, 'first')
    flush(page)
    page.open_session()
    flush(page)
    page.tab.reload()
    page.wait_for('view.stream?.readyState === 1')
    page.eval('clearSession()')
    assert composer(page) == ['for a new conversation', ['first'], ['first.png']]


def test_git_editor_reloads_other_window_draft_without_interrupting_edits(page):
    subprocess.run(['git', 'init', '-q'], cwd=page.project, check=True)
    (Path(page.project) / 'new').touch()
    page.open_session()
    field = '.git-content input:not([type=checkbox])'
    page.eval('freehandWorkbench.open("git")')
    page.tab.locator(field).fill('started here')
    flush(page)
    other = another_window(page)
    other.eval('freehandWorkbench.open("git")')
    other.tab.locator(field).fill('finished there')
    flush(other)
    other.tab.close()
    page.wait_for('Object.values(recall("freehand.commitDrafts", {})).includes("finished there")')
    assert page.tab.locator(field).input_value() == 'started here'
    page.eval('freehandWorkbench.open("git")')
    assert page.tab.locator(field).input_value() == 'finished there'


def hold_send(page, endpoint='/message'):
    page.eval('''window.realApi = api; api = (path, body, ...args) => path.endsWith(ENDPOINT) && body ?
        new Promise((ok, fail) => {
          window.accept = () => ok({result:'started'});
          window.refuse = () => fail(new Error('not received'));
          window.deliver = () => realApi(path, body);
        }) : realApi(path, body, ...args); void send()'''.replace('ENDPOINT', json.dumps(endpoint)))
    page.wait_for('!!window.deliver', 5)


@pytest.mark.parametrize('stage', ['creating', 'posting', 'existing', 'acknowledged'])
def test_reload_during_slow_send_preserves_only_unsent_text_files_and_images(page, stage):
    if stage in ['existing', 'acknowledged']:
        page.open_session()
    page.tab.locator('#input').fill(' /model')
    attach_pair(page, 'outgoing')
    hold_send(page, '/api/sessions' if stage == 'creating' else '/message')
    assert composer(page) == ['', [], []]
    page.tab.locator('#input').fill('another thought')
    attach_pair(page, 'next')
    if stage == 'acknowledged':
        page.eval('accept()')
        page.wait_for('!view.sending')
    flush(page)
    sid = page.eval('view.session')
    page.tab.reload()
    if stage == 'creating':
        page.wait_for('view.overview && !!document.querySelector("#log .welcome")')
    else:
        page.wait_for(f'view.session === "{sid}" && view.stream?.readyState === 1')
    expected = (['another thought', ['next'], ['next.png']] if stage == 'acknowledged' else
                [' /model\n\nanother thought', ['outgoing', 'next'], ['outgoing.png', 'next.png']])
    assert composer(page) == expected
    flush(page)
    page.tab.reload()
    page.wait_for('view.overview && (view.stream?.readyState === 1 || !!document.querySelector("#log .welcome"))')
    assert composer(page) == expected


def test_refused_message_returns_only_to_its_own_chat_with_original_whitespace(page):
    page.open_session()
    sid = page.eval('view.session')
    page.tab.locator('#input').fill('  /new  ')
    attach_pair(page, 'held')
    hold_send(page)
    page.eval(f'openSession("{page.create_session()}")')
    page.tab.locator('#input').fill('unrelated')
    page.eval('refuse()')
    page.wait_for('!view.sending')
    assert composer(page) == ['unrelated', [], []]
    page.eval(f'openSession("{sid}")')
    assert composer(page) == ['  /new  ', ['held'], ['held.png']]


def test_an_identical_message_from_another_window_is_not_a_receipt(page):
    page.open_session()
    page.tab.locator('#input').fill('identical')
    hold_send(page)
    page.eval('''show({type:'user',text:'identical',n:10,queue_id:'different'});
        show({type:'queue_changed', state:{...view.state, queued_messages:[
            {text:'identical',mode:'queue',id:'older'}]}})''')
    flush(page)
    page.tab.reload()
    page.wait_for('view.stream?.readyState === 1')
    assert composer(page) == ['identical', [], []]


@pytest.mark.parametrize('disconnect', ['stream', 'network', 'reload', 'restart'])
def test_service_acceptance_clears_backup_even_without_http_reply(page, disconnect):
    page.open_session()
    sid = page.eval('view.session')
    page.tab.locator('#input').fill('delivered')
    attach_pair(page, 'held')
    hold_send(page)
    if disconnect != 'stream':
        page.eval('view.stream.close()')
    page.tab.locator('#input').fill('not sent')
    flush(page)
    assert page.eval('deliver()')['result'] == 'started'
    if disconnect in ['reload', 'restart']:
        # Neither the POST response nor the event stream reached the sending UI.
        if disconnect == 'restart':
            page.restart()
        else:
            page.tab.reload()
        page.wait_for(f'view.session === "{sid}" && view.stream?.readyState === 1')
    else:
        if disconnect == 'stream':
            page.wait_for('!view.sending', 4)
        page.eval('refuse()')
        page.wait_for('!view.sending')
    assert composer(page) == ['not sent', [], []]
    if disconnect == 'network':
        page.eval(f'openSession("{sid}")')
    # SIGKILL can land between the durable claim and the first journal entry. In that case the
    # message must appear in the recovered queue (with its picture), never also in the composer.
    if disconnect == 'restart' and page.eval('view.state.queued_messages.length'):
        queued = page.eval('view.state.queued_messages')
        assert len(queued) == 1 and queued[0]['recovered'] and len(queued[0]['images']) == 1
        assert queued[0]['text'].startswith('delivered') and page.eval('!view.sent.length && !view.state.busy')
    else:
        page.wait_for('view.sent.some(t => t.startsWith("delivered"))', 5)
        assert page.eval('view.sent.filter(t => t.startsWith("delivered")).length') == 1
        assert page.eval('!view.state.queued_messages.length')
    flush(page)
    assert not json.loads(page.eval('api("/api/workbench/state").then(s => s["freehand.pendingSends"])'))


def test_opening_a_second_window_during_send_keeps_its_independent_draft(page):
    page.open_session()
    page.tab.locator('#input').fill('pending in first')
    attach_pair(page, 'outgoing')
    hold_send(page)
    other = another_window(page)
    assert composer(other) == ['', [], []]
    other.tab.locator('#input').fill('new text')
    attach_pair(other, 'new')
    flush(other)
    other.tab.close()
    page.wait_for('recall("freehand.drafts", {})[view.session] === "new text"')
    page.eval('accept()')
    page.wait_for('!view.sending')
    flush(page)
    page.tab.reload()
    page.wait_for('view.stream?.readyState === 1')
    assert composer(page) == ['new text', ['new'], ['new.png']]


def test_reload_after_dropped_post_to_new_port_returns_the_message_once(page):
    page.open_session()
    page.tab.locator('#input').fill('pending')
    attach_pair(page, 'pending')
    hold_send(page)
    page.tab.locator('#input').fill('follow up')
    flush(page)
    for _ in range(2):
        page.restart()
        page.wait_for('view.stream?.readyState === 1')
        assert composer(page) == ['pending\n\nfollow up', ['pending'], ['pending.png']]
        assert page.eval('!view.sent.length && !view.waiting.length')
        flush(page)


def test_desktop_recovery_uses_bootstrap_revision_and_keeps_conflicting_text_separate(open_page):
    page = open_page('''window.backups = []; window.freehandDesktop = {
        saveUIState: async (_, version) => { backups.push(version); }, ackUIState: async () => {},
    };''')
    page.open_session()
    sid = page.eval('view.session')
    copies = {'conflict': {'draft': sid, 'key': 'freehand.drafts', 'value': 'recovered'}}
    patch = {'freehand.drafts': {sid: 'confirmed'}, 'freehand.recoveredDrafts': copies}
    assert page.eval('freehandStorage.flush()')
    page.eval(f'api("/api/workbench/state", {{changes:{json.dumps(patch)}}})')
    page.restart()
    page.wait_for('input.value === "confirmed"')
    assert page.eval('freehandDraftRevision > 0')
    page.tab.get_by_text('Review recovered drafts', exact=True).click(timeout=4000)
    assert page.tab.locator('.draft-recovery textarea').input_value(timeout=4000) == 'recovered'
    assert page.eval('input.value') == 'confirmed'
    page.tab.get_by_text('Add to current draft', exact=True).click(timeout=4000)
    assert page.eval('input.value') == 'recovered\n\nconfirmed'
    flush(page)
    assert page.eval('backups.at(-1).base === freehandDraftRevision')
    page.tab.get_by_text('Review recovered drafts', exact=True).click(timeout=4000)
    page.tab.get_by_text('Discard copy', exact=True).click(timeout=4000)
    page.tab.locator('dialog[open]').get_by_text('Discard copy', exact=True).click(timeout=4000)
    page.wait_for('!Object.keys(recall("freehand.recoveredDrafts", {})).length')
    flush(page)
    page.restart()
    page.wait_for('input.value === "recovered\\n\\nconfirmed"')
    assert not page.tab.get_by_text('Review recovered drafts', exact=True).is_visible()
