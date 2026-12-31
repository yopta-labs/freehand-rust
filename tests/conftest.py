"""Изолированные браузерные тесты на настоящем сервере freehand web."""
import json
from contextlib import ExitStack
import os
import select
import shutil
import signal
import subprocess
from pathlib import Path

import pytest
from playwright.sync_api import sync_playwright

from browser_ui import BrowserPage

ROOT = Path(__file__).resolve().parents[1]


@pytest.fixture(scope="session")
def browser():
    chrome = os.environ.get("FREEHAND_CHROME") or next(
        (path for path in (
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
            shutil.which("google-chrome"),
            shutil.which("google-chrome-stable"),
            shutil.which("chromium"),
            shutil.which("chromium-browser"),
        ) if path and os.access(path, os.X_OK)), None)
    with sync_playwright() as playwright:
        chrome = chrome or playwright.chromium.executable_path
        if not os.access(chrome, os.X_OK):
            pytest.fail("Установите Chrome или укажите путь к Chromium в FREEHAND_CHROME")
        instance = playwright.chromium.launch(
            executable_path=chrome,
            args=["--blink-settings=primaryHoverType=2,availableHoverTypes=2,"
                  "primaryPointerType=4,availablePointerTypes=4"],
        )
        yield instance
        instance.close()


@pytest.fixture
def open_page(tmp_path, browser):
    binary = Path(os.environ.get("FREEHAND_BIN", ROOT / "rust/target/debug/freehand")).resolve()
    if not binary.is_file():
        pytest.fail(f"Соберите CLI или укажите FREEHAND_BIN. Нет файла {binary}")
    home, project = tmp_path / "profile", tmp_path / "project"
    home.mkdir()
    project.mkdir()
    config = {
        "provider": "openai-responses", "api_base": "http://127.0.0.1:1/v1", "model": "gpt-4.1",
        "auth": "none", "next_question": False, "model_catalog_url": None, "projects": {str(project): "trusted"},
    }
    (home / "config.json").write_text(json.dumps(config), encoding="utf-8")
    env = {
        "PATH": os.environ["PATH"], "HOME": str(tmp_path), "FREEHAND_HOME": str(home),
        "LANG": "en_US.UTF-8", "TMPDIR": str(tmp_path),
    }
    with ExitStack() as processes:
        def start():
            proc = processes.enter_context(subprocess.Popen(
                [binary, "web", "--no-open", "--json"], cwd=project, env=env,
                stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True))
            processes.callback(proc.kill)
            if not select.select([proc.stdout], [], [], 15)[0]:
                pytest.fail("Сервер freehand web не запустился за 15 секунд")
            return proc, json.loads(proc.stdout.readline())["url"]

        server, url = start()
        with browser.new_context(locale="en-US", reduced_motion="reduce",
                                 viewport={"width": 1280, "height": 860}) as context:
            ui = BrowserPage(context.new_page(), home, project)

            def launch(init_script=None):
                if init_script is not None:
                    ui.tab.add_init_script(init_script)
                ui.navigate(url)
                return ui

            def restart(*, graceful=False):
                nonlocal server, url
                if graceful:
                    server.send_signal(signal.SIGINT)
                    assert server.wait(timeout=5) == 0
                else:
                    server.kill()
                    server.wait(timeout=5)
                server, url = start()
                ui.navigate(url)

            ui.restart = restart
            yield launch
            assert not ui.exceptions


@pytest.fixture
def page(open_page):
    return open_page()
