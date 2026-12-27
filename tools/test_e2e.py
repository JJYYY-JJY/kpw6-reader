#!/usr/bin/env python3
"""What of tools/e2e.py can be checked without a Kindle (run in CI):

1. Every log line it waits for is one the app can print: the start of each pattern is the start
   of an outln!/elog! format in src/ (a renamed or reworded line would make the device run time
   out instead of failing here).
2. Every button it taps is one the app has: the name before "(" is a variant of the app's Act,
   or of the menu's Hit or TocHit.
3. A run on a "Kindle" that never shows the app (ssh answered here) fails cleanly: the summary
   is in Chinese and says what did not run, and the light, the Wi-Fi, the screen and the test
   folder are put back; nothing outside the test folder, its binary and /var/tmp is removed or
   written.
4. A Kindle without Wi-Fi is told so before anything runs.

    python3 -I tools/test_e2e.py
"""
import contextlib
import hashlib
import io
import os
import re
import socket
import subprocess
import sys
import tempfile
import unittest

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "tools"))
import e2e  # noqa: E402

SRC = os.path.join(ROOT, "src")
def read(path, mode="r"):
    with open(path, mode, **({} if "b" in mode else {"encoding": "utf-8"})) as f:
        return f.read()


E2E = read(os.path.join(ROOT, "tools", "e2e.py"))


def rust_sources():
    for d, _, files in os.walk(SRC):
        for f in files:
            if f.endswith(".rs"):
                yield read(os.path.join(d, f))


def literal_prefix(s, fmt=False):
    """The text a pattern (or a format string) starts with, up to its first special part."""
    s = s[1:] if s.startswith("^") else s
    stop = "{" if fmt else "\\([.*+?{$|"
    for i, c in enumerate(s):
        if c in stop:
            return s[:i]
    return s


def could_start(fmt, text):
    """Whether a line printed by Rust format `fmt` can start with `text`: its literal parts
    match, and each {...} takes any run of characters."""
    parts = re.split(r"(\{[^{}]*\})", fmt.replace("{{", "\0").replace("}}", "\1"))
    parts = [p.replace("\0", "{").replace("\1", "}") for p in parts if p]

    def go(i, t):
        if not t:
            return True
        if i == len(parts):
            return False
        p = parts[i]
        if p.startswith("{") and p.endswith("}") and len(p) >= 2:
            return any(go(i + 1, t[k:]) for k in range(len(t) + 1))
        if t.startswith(p):
            return go(i + 1, t[len(p):])
        return p.startswith(t)

    return go(0, text)


class Patterns(unittest.TestCase):
    def test_waited_lines_are_printed_by_the_app(self):
        formats = set()
        for text in rust_sources():
            for m in re.finditer(r'\b(?:outln|elog)!\(\s*"((?:[^"\\]|\\.)*)"', text):
                # A format that starts with a value could print anything: it tells nothing.
                if len(literal_prefix(m.group(1), fmt=True)) >= 3:
                    formats.add(m.group(1).replace('\\"', '"'))
        waited = re.findall(r'wait\(\s*r?f?r?"((?:[^"\\]|\\.)*)"', E2E) + re.findall(r"wait\(\s*r?f?r?'((?:[^'\\]|\\.)*)'", E2E)
        # And the lines it looks for in the log itself (re.findall/re.search on "^...").
        waited += re.findall(r're\.(?:findall|search)\(\s*rf?"(\^(?:[^"\\]|\\.)*)"', E2E)
        self.assertGreater(len(waited), 100)
        missing = []
        for w in waited:
            p = literal_prefix(w)
            if len(p) < 3:
                continue
            if not any(could_start(f, p) for f in formats):
                missing.append(w)
        self.assertEqual(missing, [], "lines e2e.py waits for that the app never prints")

    def test_the_page_number_row_is_where_the_check_taps(self):
        items = re.findall(r'key: "(\w+)"', read(os.path.join(ROOT, "src", "settings.rs")).split("pub const ITEMS")[1].split("];")[0])
        self.assertEqual(items.index("pagenum"), e2e.PAGENUM, items)
        for key, at in (("readtime", e2e.READTIME), ("shelfdelete", e2e.SHELFDELETE), ("taps", e2e.TAPS), ("progress", e2e.PROGRESS)):
            self.assertEqual(items.index(key), at, key)

    def test_tapped_buttons_exist(self):
        variants = set()
        for text in rust_sources():
            for m in re.finditer(r"\benum (?:Act|Hit|TocHit) \{(.*?)\n\}", text, re.S):
                variants.update(re.findall(r"^\s+([A-Z][A-Za-z0-9]*)\b", m.group(1), re.M))
        self.assertIn("ShelfSearch", variants)
        names = re.findall(r'tap_(?:act|menu|toc)\(\s*f?\'([^\']+)\'', E2E) + re.findall(r'tap_(?:act|menu|toc)\(\s*f?"([^"]+)"', E2E)
        names += re.findall(r'"(\w+\(\d+\))" (?:not )?in app\.\w+\(\)', E2E)
        self.assertGreater(len(names), 50)
        unknown = sorted({n for n in names if re.match(r"[A-Za-z]\w*", n) and re.match(r"\w+", n).group(0) not in variants})
        self.assertEqual(unknown, [], "buttons e2e.py taps that the app does not have")


class FakeKindle:
    """ssh answered here: a Kindle that is awake with its Wi-Fi up, on which the app never
    shows its first screen."""

    def __init__(self, binary, wifi="up", running=False):
        self.md5 = hashlib.md5(read(binary, "rb")).hexdigest()
        self.wifi = wifi
        # kpw6 already up on the Kindle (the user reading): kpw6-run.sh's lock is there.
        self.running = running
        self.calls = []

    def ssh(self, cmd, data=None, timeout=120):
        self.calls.append(cmd)
        if self.running == "once launched" and "kpw6-run.sh" in cmd:
            self.running = True
        answers = {
            "lipc-get-prop com.lab126.powerd state": "active",
            "lipc-get-prop com.lab126.powerd flIntensity": "12",
            "lipc-get-prop com.lab126.powerd currentAmberLevel 2>/dev/null; true": "5",
            "lipc-get-prop com.lab126.cmd wirelessEnable": "1",
        }
        if cmd in answers:
            return 0, (answers[cmd] + "\n").encode(), ""
        if cmd.startswith("md5sum "):
            return 0, f"{self.md5}  x\n".encode(), ""
        if "operstate" in cmd:
            return 0, (self.wifi + "\n").encode(), ""
        if cmd.startswith("ls /var/tmp/kpw6/"):
            return 0, (b"lock\nlog\nrescue.sh\n" if self.running is True else b""), ""
        return 0, b"", ""


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Run(unittest.TestCase):
    def run_e2e(self, kindle, out_dir, binary):
        never = lambda self, pattern, timeout=30, after=0: (_ for _ in ()).throw(e2e.Fail(f"timed out waiting for /{pattern}/"))
        old = (e2e.ssh, e2e.App.wait)
        e2e.ssh, e2e.App.wait = kindle.ssh, never
        printed = io.StringIO()
        try:
            with contextlib.redirect_stdout(printed), self.assertRaises(SystemExit) as done:
                e2e.main(["--host", "127.0.0.1", "--port", str(free_port()), "--bin", binary, "--out", out_dir])
        finally:
            e2e.ssh, e2e.App.wait = old
        return done.exception.code, printed.getvalue()

    def check_safe(self, calls):
        allowed = (e2e.DEV_DIR, e2e.DEV_BIN, "/var/tmp/")
        for c in calls:
            for m in re.finditer(r"(?:rm -r?f|mv -f|mv|cat >|>|mkfifo|tar -C) +((?:\S+ ?)+)", c):
                for path in m.group(1).split():
                    if path.startswith("/") and path != "/dev/null":
                        self.assertTrue(path.startswith(allowed), f"{c!r} touches {path}")

    def test_a_failed_run_puts_everything_back(self):
        with tempfile.TemporaryDirectory() as t:
            binary = os.path.join(t, "kpw6")
            with open(binary, "wb") as f:
                f.write(b"\x7fELF test")
            # The app this check started holds the screen when the first step fails.
            kindle = FakeKindle(binary, running="once launched")
            code, text = self.run_e2e(kindle, os.path.join(t, "out"), binary)
        self.assertEqual(code, 1)
        self.assertIn("== kpw6 真机检查 ==", text)
        self.assertIn("✗ 启动", text)
        self.assertTrue(text.startswith(f"kpw6 真机检查：预计约 {e2e.EXPECTED_MIN} 分钟"), text[:80])
        self.assertIn("这次用时：", text)
        self.assertIn("Kindle 界面恢复：没跑", text)
        self.assertIn("需要人看或动手：", text)
        self.assertIn("下载时插 USB", text)
        calls = kindle.calls
        put_back = [
            "sh /var/tmp/kpw6/rescue.sh",
            "lipc-set-prop -i com.lab126.powerd flIntensity 12",
            "lipc-set-prop com.lab126.cmd wirelessEnable 1",
            f"rm -f {e2e.FIFO}",
            f"rm -rf {e2e.DEV_DIR} {e2e.DEV_BIN} {e2e.DEV_BIN}.tmp",
        ]
        for c in put_back:
            self.assertIn(c, calls)
        self.check_safe(calls)
        # The app ran with its own folder for every state file.
        launch = next(c for c in calls if "kpw6-run.sh" in c)
        self.assertIn(f"KPW6_PICA_DIR={e2e.DEV_DIR}", launch)
        self.assertIn(f"--state {e2e.DEV_DIR}/progress.txt", launch)
        self.assertIn(f"KPW6_SHELF={e2e.DEV_DIR}/shelf", launch)

    def test_no_wifi_is_said_first(self):
        with tempfile.TemporaryDirectory() as t:
            binary = os.path.join(t, "kpw6")
            with open(binary, "wb") as f:
                f.write(b"\x7fELF test")
            kindle = FakeKindle(binary, wifi="down")
            code, text = self.run_e2e(kindle, os.path.join(t, "out"), binary)
        self.assertEqual(code, 1)
        self.assertIn("Wi-Fi 没连上", text)
        self.assertNotIn("✓", text)
        self.check_safe(kindle.calls)


    def test_the_reader_already_open_is_left_alone(self):
        # The user is reading with kpw6 when the check starts: it says so and stops, and it does
        # not close their reader (the rescue ends every kpw6 process) or touch the Kindle.
        with tempfile.TemporaryDirectory() as t:
            binary = os.path.join(t, "kpw6")
            with open(binary, "wb") as f:
                f.write(b"\x7fELF test")
            kindle = FakeKindle(binary, running=True)
            code, text = self.run_e2e(kindle, os.path.join(t, "out"), binary)
        self.assertEqual(code, 1)
        self.assertIn("kpw6 正在运行", text)
        self.assertNotIn("✓", text)
        for c in kindle.calls:
            self.assertNotIn("rescue.sh", c)
            self.assertNotIn("kpw6-run.sh", c)
            self.assertNotIn("lipc-set-prop", c)
        self.check_safe(kindle.calls)

class Windows(unittest.TestCase):
    """What differs on a Windows PC (run there by the windows workflow)."""

    def test_the_summary_prints_through_a_pipe(self):
        # A pipe on Windows gets the ANSI code page by default, which has no ✓: UTF-8 instead.
        env = {k: v for k, v in os.environ.items() if k not in ("PYTHONIOENCODING", "PYTHONUTF8")}
        code = ("import sys; sys.path.insert(0, sys.argv[1]); import e2e; e2e.setup_console(); "
                "print(e2e.summary([('start', True, '1s')], [('start', None)], {}, set(), 'out'))")
        r = subprocess.run([sys.executable, "-I", "-c", code, os.path.join(ROOT, "tools")], capture_output=True, env=env)
        self.assertEqual(r.returncode, 0, r.stderr.decode(errors="replace"))
        text = r.stdout.decode("utf-8")
        self.assertIn("✓ 启动", text)
        self.assertIn("需要人看或动手", text)

    def test_the_binary_from_ci(self):
        with tempfile.TemporaryDirectory() as t:
            # A stand-in for the GitHub CLI: the runs list, then the artifact.
            fake = os.path.join(t, "fake_gh.py")
            with open(fake, "w", encoding="utf-8") as f:
                f.write(
                    "import json, os, sys\n"
                    "a = sys.argv[1:]\n"
                    "if a[:2] == ['run', 'list']:\n"
                    "    print(json.dumps([{'databaseId': 42, 'headSha': 'abcdef0123'}]))\n"
                    "elif a[:2] == ['run', 'download'] and a[2] == '42':\n"
                    "    d = a[a.index('--dir') + 1]\n"
                    "    open(os.path.join(d, 'kpw6'), 'wb').write(b'ELF')\n"
                    "else:\n"
                    "    sys.exit(1)\n"
                )
            bin_dir = os.path.join(t, "bin")
            os.mkdir(bin_dir)
            if os.name == "nt":
                with open(os.path.join(bin_dir, "gh.bat"), "w") as f:
                    f.write(f'@"{sys.executable}" "{fake}" %*\n')
            else:
                with open(os.path.join(bin_dir, "gh"), "w") as f:
                    f.write(f'#!/bin/sh\nexec "{sys.executable}" "{fake}" "$@"\n')
                os.chmod(os.path.join(bin_dir, "gh"), 0o755)
            old = os.environ["PATH"]
            os.environ["PATH"] = bin_dir + os.pathsep + old
            try:
                with contextlib.redirect_stdout(io.StringIO()):
                    path = e2e.ci_binary(os.path.join(t, "ci"))
                    # Again: the old one is replaced, not in the way.
                    self.assertEqual(e2e.ci_binary(os.path.join(t, "ci")), path)
            finally:
                os.environ["PATH"] = old
            self.assertEqual(read(path, "rb"), b"ELF")
            # No GitHub CLI: said so.
            os.environ["PATH"] = t
            try:
                with self.assertRaises(e2e.Fail) as no:
                    e2e.ci_binary(os.path.join(t, "ci2"))
            finally:
                os.environ["PATH"] = old
            self.assertIn("GitHub CLI", str(no.exception))


def host_binary():
    for kind in ("debug", "release"):
        exe = os.path.join(ROOT, "target", kind, "kpw6.exe" if os.name == "nt" else "kpw6")
        if os.path.exists(exe):
            return exe
    return None


class CropBook(unittest.TestCase):
    """The device check's crop step, run here with this computer's build (`kpw6 sim` needs no
    screen): what it checks on the Kindle holds for the same pages and code."""

    def test_the_crop_book_passes_here(self):
        exe = host_binary()
        gen = os.path.join(ROOT, "testdata", "generated")
        if not exe or not os.path.exists(os.path.join(gen, "crop10.png")):
            self.skipTest("no host build (cargo build) or no generated pages (tools/gen_testpages.py)")
        with tempfile.TemporaryDirectory() as t:
            book = os.path.join(t, "crop-book")
            os.mkdir(book)
            for name in e2e.CROP_PAGES:
                with open(os.path.join(book, name), "wb") as f:
                    f.write(read(os.path.join(gen, name), "rb"))
            state = os.path.join(t, "state.txt")
            run = lambda: subprocess.run([exe, "sim", book, "--state", state, "--from-start", "--script", "f" * 11, "--pause-ms", "0", "--refresh-ms", "1"],
                                         capture_output=True, text=True, encoding="utf-8").stdout
            first, second = run(), run()
            ok, info = e2e.crop_check(first, second)
            self.assertTrue(ok, info)

    def test_the_check_says_what_is_wrong(self):
        def line(name, part, x, y, w, h, W=1800):
            return f"crop {name} {part}/1: {x} {y} {w} {h} of {W} 2560\n"
        sizes = [2217, 2345] * 5
        first = "".join(line(n, 1, 190, 170, 1457, sizes[k]) for k, n in enumerate(e2e.CROP_PAGES[:9]))
        good = "".join(line(n, 1, 190, 170, 1458, 2348) for n in e2e.CROP_PAGES[:9])
        good += line("crop10.png", 1, 1866, 179, 1676, 2201, 3600) + line("crop10.png", 2, 174, 180, 1680, 2200, 3600)
        self.assertTrue(e2e.crop_check(first, good)[0])
        self.assertIn("大小不一样", e2e.crop_check(first, good.replace("1458 2348", "1458 2217", 1))[1])
        self.assertIn("黑边", e2e.crop_check(first, good.replace("crop09.png 1/1: 190", "crop09.png 1/1: 0"))[1])
        middle = good.replace("1866 179 1676", "1800 179 1742").replace("174 180 1680", "174 180 1626")
        self.assertIn("中缝", e2e.crop_check(first, middle)[1])
        self.assertIn("裁剪记录", e2e.crop_check(first, "")[1])


class Summary(unittest.TestCase):
    def test_summary_reads_in_chinese(self):
        steps = [("start", None), ("long reading", None), ("quit", None)]
        results = [("start", True, "3.1s"), ("long reading", False, "memory grew from 1 KB to 40000 KB\nmore")]
        text = e2e.summary(results, steps, {"长时间阅读": "翻 200 页"}, {"手指点按和滑动"}, "/tmp/x")
        self.assertIn("自动检查：3 项，通过 1 项，没过 2 项", text)
        self.assertIn("✓ 启动（3.1s）", text)
        self.assertIn("✗ 长时间阅读的内存：memory grew from 1 KB to 40000 KB", text)
        self.assertNotIn("more", text)
        self.assertIn("- 退出：没跑", text)
        self.assertIn("长时间阅读：翻 200 页", text)
        self.assertNotIn("手指点按和滑动：", text)
        self.assertIn("1. 下载时插 USB", text)


    def test_the_quick_summary_is_short(self):
        steps = [(n, None) for n in e2e.QUICK]
        results = [(n, True, "2.0s") for n in e2e.QUICK]
        numbers = {"启动用时": "3.2 秒", "电量": "应用读到 80%", "暖光": "原来 5/24", "翻页": "中位 400 毫秒"}
        text = e2e.summary(results, steps, numbers, set(), "/tmp/x", quick=True)
        self.assertIn("== kpw6 真机检查（快速）==", text)
        self.assertIn(f"自动检查：{len(e2e.QUICK)} 项，通过 {len(e2e.QUICK)} 项", text)
        self.assertNotIn("下载时插 USB", text, "the full check's hands-on items stay out")
        self.assertIn("page-inverted", text)
        self.assertLess(len(text.splitlines()), 25, "short enough to paste into a chat")
        self.assertTrue(all(n in e2e.NAMES for n in e2e.QUICK), [n for n in e2e.QUICK if n not in e2e.NAMES])
        self.assertEqual(e2e.QUICK[0], "start")
        self.assertEqual(e2e.QUICK[-2:], ["quit", "kindle ui back"])


if __name__ == "__main__":
    unittest.main()
