"""User-level browser input: hit-test real controls before sending pointer and keyboard events."""
from __future__ import annotations

import base64
import json
import os
import time
import uuid
from urllib.parse import urlsplit
from pathlib import Path


def seed_session(home, project, events=(), **usage):
    sid = time.strftime("%Y%m%d-%H%M%S-") + uuid.uuid4().hex[:6]
    folder = home / "sessions" / sid
    (folder / "log").mkdir(parents=True)
    (folder / ".state").mkdir()
    config = json.loads((home / "config.json").read_text(encoding="utf-8"))
    files = {
        "session.json": dict(id=sid, project=str(project), cwd=str(project), interactive=True, created=time.time()),
        "config.json": dict(config, workdir=str(project), interactive=True, web=True),
        ".state/meta.json": dict(session_id=sid, **usage),
        "transcript.json": [],
    }
    for name, value in files.items():
        (folder / name).write_text(json.dumps(value), encoding="utf-8")
    with (folder / "log/journal.jsonl").open("w", encoding="utf-8") as journal:
        for event in events:
            print(json.dumps(event), file=journal)
    return sid


class BrowserPage:
    """Каждая страница работает со своим профилем и сервером Rust."""

    def __init__(self, tab, home, project):
        self.home = home
        self.project = str(project)
        self.tab = tab
        self.actions = []
        self.exceptions = []
        tab.on("pageerror", lambda error: self.exceptions.append(error.message))
        self.call = tab.context.new_cdp_session(tab).send

    def navigate(self, url):
        # Old EventSource callbacks can still navigate the previous document during a restart.
        # Wait for the new origin, which may restore the last chat instead of showing the welcome page.
        if self.tab.url != "about:blank":
            self.tab.goto("about:blank")
        self.tab.goto(url, wait_until="domcontentloaded")
        assert urlsplit(self.tab.url).netloc == urlsplit(url).netloc
        self.wait_for("Boolean(view.overview && window.freehandWorkbench && "
                      "(document.querySelector('#log .welcome') || (view.session && view.state)))")

    def eval(self, expression):
        response = self.call("Runtime.evaluate", {
            "expression": expression, "awaitPromise": True, "returnByValue": True, "timeout": 15000,
        })
        if "exceptionDetails" in response:
            error = response["exceptionDetails"]
            raise AssertionError(error.get("exception", {}).get("description", error["text"]))
        return response["result"].get("value")

    def wait_for(self, expression, timeout=15):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if self.eval(expression):
                return
            time.sleep(0.05)
        raise AssertionError(f"Не выполнено условие {expression}. Ошибки JS {self.exceptions}")

    def set_viewport(self, width, height):
        self.call("Emulation.setDeviceMetricsOverride", {
            "width": width, "height": height, "deviceScaleFactor": 1, "mobile": width < 600,
        })
        self.eval("new Promise(done => requestAnimationFrame(() => requestAnimationFrame(() => done(true))))")

    def create_session(self, events=(), **usage):
        return seed_session(self.home, self.project, events, **usage)

    def open_session(self, **usage):
        sid = self.create_session(**usage)
        self.eval(f'openSession("{sid}")')
        self.wait_for(f'view.session === "{sid}" && Boolean(view.state)')


def click(page, selector):
    page.actions.append({"click": selector})
    point = page.eval("""(async () => {
      let node = document.querySelector(SELECTOR);
      if (!node || !node.checkVisibility() || node.disabled) return null;
      // Wait only for short transform animations (e.g. drawer slide-in) so the control does not move under the pointer.
      const settling = document.getAnimations().filter(a => {
        const end = a.effect?.getComputedTiming().endTime;
        const target = a.effect?.target;
        return a.playState === 'running' && Number.isFinite(end) && end <= 1000
          && target?.contains?.(node) && getComputedStyle(target).transform !== 'none';
      });
      if (settling.length) await Promise.all(settling.map(a => a.finished.catch(() => {})));
      node = document.querySelector(SELECTOR);
      if (!node || !node.checkVisibility() || node.disabled) return null;
      node.scrollIntoView({block: 'nearest', inline: 'nearest'});
      const r = node.getBoundingClientRect();
      for (const fx of [.5, .1, .9]) for (const fy of [.5, .1, .9]) {
        const x = r.x + r.width * fx, y = r.y + r.height * fy;
        if (node.contains(document.elementFromPoint(x, y))) return [x, y];
      }
      return null;
    })()""".replace("SELECTOR", json.dumps(selector)))
    assert point, f"Control is hidden, disabled or covered: {selector}"
    x, y = point
    page.call("Input.dispatchMouseEvent", {"type": "mouseMoved", "x": x, "y": y})
    for kind in ("mousePressed", "mouseReleased"):
        page.call("Input.dispatchMouseEvent", {"type": kind, "x": x, "y": y, "button": "left", "clickCount": 1})


def key(page, name, modifiers=0):
    page.actions.append({"key": name, "modifiers": modifiers})
    special = {"Tab": 9, "Enter": 13, "Escape": 27, "Home": 36, "End": 35,
               "ArrowLeft": 37, "ArrowUp": 38, "ArrowRight": 39, "ArrowDown": 40}
    code = special.get(name, ord(name.upper()) if len(name) == 1 else 0)
    physical = f"Key{name.upper()}" if len(name) == 1 and name.isalpha() else name
    for kind in ("keyDown", "keyUp"):
        event = {"type": kind, "key": name, "code": physical, "windowsVirtualKeyCode": code, "modifiers": modifiers}
        if kind == "keyDown" and not modifiers & (2 | 4 | 1):
            if name == "Enter":
                event["text"] = "\r"
            elif len(name) == 1:
                event["text"] = name
        page.call("Input.dispatchKeyEvent", event)


def review_screenshots(page, name):
    directory = os.environ.get("FREEHAND_UI_SCREENSHOTS")
    if not directory:
        return
    folder = Path(directory)
    folder.mkdir(parents=True, exist_ok=True)
    theme = page.eval("document.documentElement.dataset.theme || 'system'")
    try:
        for variant in ("light", "dark"):
            page.eval(f"applyTheme({json.dumps(variant)})")
            page.eval("Promise.all(document.getAnimations().filter(a => a.playState === 'running' "
                      "&& Number.isFinite(a.effect?.getComputedTiming().endTime))"
                      ".map(a => a.finished.catch(() => {}))).then(() => true)")
            image = page.call("Page.captureScreenshot", {"format": "png"})
            (folder / f"{name}-{variant}.png").write_bytes(base64.b64decode(image["data"]))
    finally:
        page.eval(f"applyTheme({json.dumps(theme)})")
