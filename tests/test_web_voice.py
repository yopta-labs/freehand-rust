"""The Tauri voice bridge is the only microphone boundary. Browser tests never record audio."""
from __future__ import annotations

import pytest

import browser_ui as ui


def fake_voice(page):
    page.eval("""window.calls = [];
      setupVoice(async (action, id, update) => {
        calls.push([action, id]);
        if (action === 'start') {
          window.partial = update;
          update({listening: true, text: 'Привет <b>', level: 0.4});
          return new Promise(resolve => window.finishVoice = text => resolve({text}));
        }
      });
      input.focus(); input.value = 'До замена после'; grow(); input.setSelectionRange(3, 9);""")


def test_dictation_is_desktop_only_and_replaces_selection_once_without_sending(page):
    assert page.eval("$('voice').hidden")
    fake_voice(page)
    ui.click(page, "#voice")
    assert page.eval("$('voice-preview').textContent") == 'Привет <b>'
    assert not page.eval("$('voice-preview').querySelector('b') !== null")
    assert page.eval("input.value === drafts[draftKey()] && input.value === 'До замена после'")
    page.eval("input.focus()")
    ui.key(page, "Enter")
    assert page.eval("calls[1][0] === 'finish' && calls[0][1] === calls[1][1]")
    page.eval("finishVoice('привет')")
    page.wait_for("!view.voice")
    assert page.eval("input.value") == 'До привет после'
    assert page.eval("input.selectionStart") == len('До привет')
    assert page.eval("drafts[draftKey()] === input.value && $('voice-preview').hidden && !view.session")
    page.eval("document.execCommand('undo')")
    assert page.eval("input.value") == 'До замена после'


@pytest.mark.parametrize('action', ['escape', 'switch', 'button'])
def test_voice_cancel_rejects_late_updates_even_during_an_agent_turn(page, action):
    fake_voice(page)
    page.eval("view.state = {busy:true}")
    ui.key(page, 'd', modifiers=10)
    page.wait_for("view.voice?.listening")
    if action == 'escape':
        ui.key(page, 'Escape')
    elif action == 'switch':
        page.eval('clearSession()')
    else:
        ui.click(page, '#voice-cancel')
    assert page.eval("!view.voice && !view.state?.stopping && calls[1][0] === 'cancel'")
    page.eval("partial({listening: true, text: 'late'}); finishVoice('late')")
    assert page.eval("input.value === 'До замена после' && $('voice-preview').textContent === ''")


def test_voice_download_requires_consent_and_does_not_open_microphone_after_install(page):
    page.eval("""window.calls = [];
      setupVoice(async (action, id, update) => {
        calls.push(action);
        if (action === 'start') return {missing:true};
        if (action === 'install') { update({percent:43}); return new Promise(r => window.done = r); }
      });""")
    ui.click(page, '#voice')
    page.wait_for('dialog.open')
    assert '251 MB' in page.eval('dialog.textContent')
    ui.key(page, 'Escape')
    page.wait_for('!view.voice')
    assert page.eval('calls') == ['start']
    ui.click(page, '#voice')
    page.wait_for('dialog.open')
    ui.click(page, '#dialog .btn.ink')
    page.wait_for("$('voice-state').textContent.includes('43%')")
    page.eval('done({installed:true})')
    page.wait_for('!view.voice')
    assert page.eval('calls') == ['start', 'start', 'install']
    assert page.eval("!$('voice').disabled && $('voice-track').hidden")


def test_microphone_failure_preserves_draft_and_allows_retry(page):
    page.eval("""setupVoice(async () => { throw new Error('No microphone'); });
      input.value = 'Оставить'; grow();""")
    ui.click(page, '#voice')
    page.wait_for("$('toasts').textContent.includes('No microphone')")
    assert page.eval("!view.voice && input.value === 'Оставить' && !$('voice').disabled")


def test_mic_button_finishes_at_caret_and_keeps_adjacent_punctuation(page):
    fake_voice(page)
    page.eval("input.value = 'Привет!'; grow(); input.setSelectionRange(6, 6)")
    ui.click(page, '#voice')
    page.wait_for('view.voice?.listening')
    assert page.eval("!$('send').getClientRects().length && !$('voice-meter').getClientRects().length")
    page.call('Emulation.setEmulatedMedia', {
        'features': [{'name': 'prefers-reduced-motion', 'value': 'no-preference'}]})
    page.wait_for("$('voice-meter').getClientRects().length > 0")
    ui.click(page, '#voice')
    assert page.eval("calls[1][0] === 'finish' && $('voice').disabled")
    page.eval("finishVoice(' мир ')")
    page.wait_for('!view.voice')
    assert page.eval('input.value') == 'Привет мир!'
    assert page.eval("input.selectionStart === 10 && $('send').getClientRects().length > 0")


def test_silence_never_deletes_selected_text_or_submits_draft(page):
    fake_voice(page)
    ui.click(page, '#voice')
    page.wait_for('view.voice?.listening')
    page.eval("send(); finishVoice(' ')")
    page.wait_for('!view.voice')
    assert page.eval("$('toasts').textContent.includes('No speech detected') && !view.session")
    assert page.eval("input.value === 'До замена после' && drafts[draftKey()] === input.value")


def test_voice_preferences_select_input_and_rebind_shortcut(page):
    page.eval("""window.calls=[];
        setupVoice(async (action,id,update,options) => {
          calls.push(action);
          if (action==='devices') return [{id:'alsa:1', name:'USB <mic>'}];
          if (action==='start') {
            window.lastOptions=options; update({listening:true});
            return new Promise(r=>window.resolveVoice=r);
          }
        });
        void openSettings('voice')""")
    page.wait_for("$('voice-deviceId')?.options.length===2")
    assert page.eval("$('voice-deviceId').options[1].textContent") == 'USB <mic>'
    assert page.eval("voicePrefs().idleMinutes===5 && voicePrefs().silenceMs===0 && !voicePrefs().hold")
    page.eval("""for (const [k,v] of Object.entries({deviceId:'alsa:1',silenceMs:'2000',idleMinutes:'1'})) {
        const field=$('voice-'+k);field.value=v;field.dispatchEvent(new Event('change'));
    }""")
    ui.click(page, "#dialog [aria-label='Push to talk']")
    assert page.eval('calls') == ['devices', 'unload']
    ui.click(page, '#dialog .keys-button')
    page.wait_for("!!dialog.querySelector('[data-combo=\"Mod+Shift+D\"]')")
    ui.click(page, '#dialog [data-combo="Mod+Shift+D"]')
    ui.key(page, 'm', modifiers=10)
    assert page.eval('voiceBinding()') == 'Mod+Shift+M'
    ui.key(page, 'Escape')
    page.wait_for('!dialog.open')
    ui.key(page, 'd', modifiers=10)
    assert page.eval('!view.voice')
    ui.key(page, 'm', modifiers=10)
    assert page.eval('calls.slice(-2)') == ['start', 'finish']
    assert page.eval('lastOptions') == {'deviceId': 'alsa:1', 'silenceMs': 2000, 'idleMinutes': 1, 'hold': True}
    page.eval("resolveVoice({text:'Готово'})")
    page.wait_for("!view.voice && input.value==='Готово'")


def test_push_to_talk_pointer_release_finishes_exactly_once(page):
    fake_voice(page)
    page.eval("keep('freehand.voice',{hold:true})")
    ui.click(page, '#voice')
    assert page.eval('calls.map(([action])=>action)') == ['start', 'finish']
    page.eval("finishVoice('текст')")
    page.wait_for('!view.voice')
    assert page.eval('input.value') == 'До текст после'


@pytest.mark.parametrize('release', ['before_ready', 'blur'])
def test_push_to_talk_never_records_after_early_release_or_focus_loss(page, release):
    page.eval("""keep('freehand.voice',{hold:true});window.calls=[];
      setupVoice(async (action,id,update)=>{
        calls.push(action);
        if (action==='start') {window.partial=update;return new Promise(r=>window.done=r);}
      });input.value='unchanged'""")
    page.call('Input.dispatchKeyEvent', {'type': 'keyDown', 'key': 'd', 'code': 'KeyD', 'modifiers': 10})
    page.wait_for('!!view.voice')
    if release == 'blur':
        page.eval("partial({listening:true});window.dispatchEvent(new Event('blur'))")
    page.call('Input.dispatchKeyEvent', {'type': 'keyUp', 'key': 'd', 'code': 'KeyD', 'modifiers': 0})
    assert page.eval('calls') == ['start', 'cancel']
    page.eval("partial({listening:true});done({text:'late'})")
    assert page.eval("!view.voice && input.value==='unchanged'")


def test_push_to_talk_releasing_modifier_first_does_not_leave_microphone_active(page):
    fake_voice(page)
    page.eval("keep('freehand.voice',{hold:true})")
    page.call('Input.dispatchKeyEvent', {'type': 'keyDown', 'key': 'd', 'code': 'KeyD', 'modifiers': 12})
    page.wait_for('view.voice?.listening')
    page.call('Input.dispatchKeyEvent', {'type': 'keyUp', 'key': 'Meta', 'code': 'MetaLeft', 'modifiers': 8})
    assert page.eval('view.voice.finishing && calls[1][0] === "finish"')
    page.call('Input.dispatchKeyEvent', {'type': 'keyUp', 'key': 'd', 'code': 'KeyD', 'modifiers': 0})
    assert page.eval('calls.length') == 2
    page.eval("finishVoice('конец')")
    page.wait_for('!view.voice')
