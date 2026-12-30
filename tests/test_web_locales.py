"""Exercise the language picker and the real bundled catalogs, without a provider."""


def test_catalogs_load_on_demand_and_last_selection_wins(page):
    page.eval("void openSettings('appearance')")
    page.wait_for("!!$('appearance-language')")
    picker = page.tab.locator('#appearance-language')
    assert picker.input_value() == 'en'
    loaded = "performance.getEntriesByType('resource').filter(r => r.name.includes('/locale-')).length"
    assert page.eval(loaded) == 0
    picker.select_option('ru')
    page.wait_for("document.documentElement.lang === 'ru' && $('settings').innerText.includes('Настройки')")
    assert page.eval(loaded) == 1
    assert picker.get_attribute('aria-label') == 'Язык'
    assert page.eval("$('input').placeholder") == 'Задайте вопрос или опишите задачу'
    assert page.eval("$('title').textContent") == 'Новая беседа'
    page.eval('freehandStorage.flush()')
    page.tab.reload()
    page.wait_for("document.documentElement.lang === 'ru' && $('settings').textContent.includes('Настройки')")
    page.eval("void openSettings('appearance')")
    page.wait_for("!!$('appearance-language')")
    assert picker.input_value() == 'ru'
    assert page.eval('''(async () => {
      const codes = [...freehandI18n.languages.keys()];
      for (const code of codes) {
        await freehandLanguage(code);
        if (document.documentElement.lang !== (code === 'zh' ? 'zh-CN' : code)) return code;
        if (code !== 'en' && freehandI18n.translate('Settings') === 'Settings') return code;
      }
      await Promise.all([freehandLanguage('ru'), freehandLanguage('de'), freehandLanguage('en')]);
      return codes.length;
    })()''') == 16
    assert page.eval("document.documentElement.lang === 'en' && $('input').placeholder.startsWith('Ask anything')")
    assert picker.get_attribute('aria-label') == 'Language'
    picker.select_option('zh')
    page.wait_for("$('settings').textContent.includes('设置')")
    picker.select_option('system')
    page.wait_for("document.documentElement.lang === 'en' && $('settings').textContent.includes('Settings')")


def test_language_never_rewrites_the_conversation_or_pending_updates(page):
    page.eval('''(async () => {
      setInput('Settings');
      for (const name of ['you', 'say', 'receipt err']) $('log').append(el('div',name,'Settings'));
      const pending = waitingNode({text:'Settings', mode:'steer', delivery:'waiting'});
      $('dock').append(pending);
      window.changeDelivery = pending.updateDelivery;
      setupVoice(async (action) => action === 'devices' ? [{id:'usb',name:'Settings'}] : null);
      $('voice-preview').textContent = 'Settings';
      await freehandLanguage('ru');
      void openSettings('voice');
    })()''')
    page.wait_for("$('voice-deviceId')?.options.length === 2 && $('dialog').innerText.includes('Микрофон')")
    assert page.eval("$('voice-deviceId').options[1].textContent") == 'Settings'
    assert page.eval("$('voice-idleMinutes').getAttribute('aria-label')") == 'Хранить модель в памяти'
    assert page.eval("[$('input').value, $('voice-preview').textContent]") == ['Settings', 'Settings']
    for selector in ('.queue-preview', '.queue-body', '#log .you', '#log .say', '#log .receipt.err'):
        assert page.tab.locator(selector).last.text_content() == 'Settings'
    assert page.tab.locator('.delivery').text_content() == 'Текущая задача'
    page.eval("changeDelivery('accepted')")
    page.wait_for("document.querySelector('.delivery').textContent === 'Уточнение принято'")
    page.eval("freehandLanguage('en')")
    assert page.tab.locator('.delivery').text_content() == 'Update accepted'
