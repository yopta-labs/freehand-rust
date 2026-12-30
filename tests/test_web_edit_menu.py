"""Tauri handles clipboard operations, the page only selects a menu."""


def test_desktop_edit_menu_routes_by_selection_without_passing_text(open_page):
    page = open_page('''window.menus = []; window.freehandDesktop = {
        platform:'linux', onCommand(){}, editMenu:async (...args)=>menus.push(args)
    }''')
    page.eval('''setInput('draft data');
        window.menuOn = node => node.dispatchEvent(new MouseEvent('contextmenu', {bubbles:true, cancelable:true}));
        $('input').focus(); $('input').setSelectionRange(0,0); menuOn($('input'));
        $('input').setSelectionRange(1,3); menuOn($('input'));
        const field = document.createElement('input'); field.type='password'; field.value='not for IPC';
        document.body.append(field); field.select(); menuOn(field); field.remove();
        const msg = el('div', 'say', 'assistant response'); log.append(msg);
        getSelection().selectAllChildren(msg); menuOn(msg); getSelection().removeAllRanges(); menuOn(msg);
        menuOn(document.querySelector('.proj-head'));''')
    assert page.eval('menus') == [[True, False], [True, True], [False, True]]
    assert page.eval("$('input').value") == 'draft data'
    assert page.tab.locator('.pop button', has_text='Rename').count() == 1
