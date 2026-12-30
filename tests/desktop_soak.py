"""Opt-in Linux Tauri/WebKit stress test. Only drive our own private Xvfb display."""
import argparse
import csv
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time

from PIL import Image, ImageChops
import psutil
from Xlib import X, display
from Xlib.ext import xtest

from browser_ui import seed_session


def seed(root):
    home, project = root / 'profile', root / 'project'
    home.mkdir()
    project.mkdir()
    config = dict(provider='openai-responses', api_base='http://127.0.0.1:1/v1', model='gpt-4.1', auth='none',
                  next_question=False, model_catalog_url=None, projects={str(project): 'trusted'})
    (home / 'config.json').write_text(json.dumps(config))
    rows = []
    # Stay below both the history page size and the legacy 96-turn threshold.
    for i in range(32):
        code = '\n'.join(f'const sample{j} = {i} + {j}; // synthetic benchmark row' for j in range(64))
        body = f'## Result {i}\n\n' + f'**Test {i}**: render this Markdown example. ' * 64 + f'\n\n```js\n{code}\n```'
        rows.extend([dict(kind='user', text=f'Scroll test {i}', ts=time.time()-100+i),
                     dict(kind='assistant', text=body), dict(kind='turn_end', status='replied')])
    seed_session(home, project, rows)
    return home, project


def frame(screen):
    # Compare only the conversation, not the clock, input caret or sidebar.
    data = screen.screen().root.get_image(365, 150, 560, 480, X.ZPixmap, 0xffffffff)
    return Image.frombytes('RGB', (560, 480), data.data, 'raw', 'BGRX')


def mouse(screen, button, count=1, x=493, y=402):
    xtest.fake_input(screen, X.MotionNotify, x=x, y=y)
    for _ in range(count):
        xtest.fake_input(screen, X.ButtonPress, button)
        xtest.fake_input(screen, X.ButtonRelease, button)
    screen.sync()


def footprint(process):
    # A fall in resident PSS may just mean the kernel swapped out shared pages. Record their
    # proportional size from the same kernel sample, not the unweighted per-process Swap total.
    lines = Path(f'/proc/{process.pid}/smaps_rollup').read_text().splitlines()
    kib = {line.split(':')[0]: int(line.split()[1]) for line in lines if line.startswith(('Pss:', 'SwapPss:'))}
    return kib['Pss'], kib['SwapPss']


def memory(process):
    web = web_swap = 0
    total, total_swap = footprint(process)
    for child in process.children(recursive=True):
        try:
            pss, swap = footprint(child)
            total += pss
            total_swap += swap
            if 'WebKitWebProcess' in child.exe():
                web += pss
                web_swap += swap
        except (psutil.NoSuchProcess, FileNotFoundError, ProcessLookupError):
            pass
    if not web or total > 2 * 1024**2:
        raise RuntimeError(f'Unexpected WebKit/tree PSS (KiB): {web}/{total}')
    kib = (process.memory_info().rss / 1024, web, total, web_swap, total_swap)
    return [round(n / 1024, 2) for n in kib]


def run(pid, screen, seconds):
    process = psutil.Process(pid)
    time.sleep(6)
    mouse(screen, 1, x=82, y=311)
    time.sleep(3)
    writer = csv.writer(sys.stdout)
    writer.writerow(['seconds', 'phase', 'cycles', 'main_rss_mib', 'web_pss_mib', 'tree_pss_mib',
                     'web_swap_pss_mib', 'tree_swap_pss_mib'])
    start = time.monotonic()
    cycles = 0

    def sample(phase):
        writer.writerow([round(time.monotonic() - start, 2), phase, cycles, *memory(process)])
        sys.stdout.flush()

    def scroll(button, count, phase):
        before = frame(screen)
        mouse(screen, button, count)
        # A GC pause or another build can delay a frame. Don't send the opposite input until the
        # scroll landed: report a slow frame separately and fail if it never changes.
        for attempt in range(10):
            time.sleep(.5)
            moved = ImageChops.difference(before, frame(screen)).getbbox()
            if moved and moved[3] - moved[1] >= 120:
                if attempt:
                    sample('late-' + phase)
                return
        raise RuntimeError(f'Transcript did not scroll {phase} at cycle {cycles} within 5 seconds')

    sample('start')
    # Alternate a reproducible burst with a quiet period to observe reclamation, not just peak RSS.
    while time.monotonic() - start < seconds:
        for _ in range(60):
            scroll(4, 100, 'up')
            scroll(5, 120, 'down')
            cycles += 1
            if cycles % 10 == 0:
                sample('scroll')
            if time.monotonic() - start >= seconds:
                break
        time.sleep(40)
        sample('idle')
    sample('complete')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--seconds', default=7200, type=int)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        home, project = seed(root)
        env = dict(PATH=os.environ['PATH'], HOME=tmp, FREEHAND_HOME=str(home), LANG='C.UTF-8',
                   GDK_BACKEND='x11', LIBGL_ALWAYS_SOFTWARE='1', NO_AT_BRIDGE='1')
        cmd = ['Xvfb', '-displayfd', '1', '-nolisten', 'tcp', '-screen', '0', '1280x860x24']
        with subprocess.Popen(cmd, stdout=subprocess.PIPE, env=env) as xvfb:
            try:
                env['DISPLAY'] = f':{int(xvfb.stdout.readline())}'
                screen = display.Display(env['DISPLAY'])
                app = subprocess.Popen([args.binary.resolve()], cwd=project, env=env, start_new_session=True,
                                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                try:
                    run(app.pid, screen, args.seconds)
                finally:
                    if app.poll() is None:
                        os.killpg(app.pid, signal.SIGKILL)
                    app.wait()
                    screen.close()
            finally:
                xvfb.terminate()


if __name__ == '__main__':
    main()
