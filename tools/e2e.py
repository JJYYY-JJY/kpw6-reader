#!/usr/bin/env python3
"""Device check, about 15 minutes (EXPECTED_MIN; --build adds the build): on-device end-to-end test of `kpw6 pica ui`: the real app on the Kindle's screen, served by
tools/fake_pica.py from this computer, driven by synthetic taps (KPW6_TAP_FIFO: they reach only
the app, never the Kindle's own UI), with screenshots (`kpw6 fbshot`) saved for review.

Needs `ssh kindle` over USB networking (this computer at --host), the Kindle awake, its
Wi-Fi able to come on (a network it knows) and no device passcode. It draws on the Kindle
(through dist/kpw6-run.sh, which gives the screen back). Uses its own data directory and binary
on the Kindle, both removed at the end (--keep keeps them): the real account, books, cache,
reading positions and bookmarks are never touched. The front light and Wi-Fi are put back as
they were, and the Kindle's own screen too, whatever happens.

    python3 -I tools/e2e.py [--build | --from-ci] [--manual] [--keep] [--bin ...] [--out DIR]
    (on Windows: py -3 -I tools/e2e.py ...; forward slashes work there too)
    --build   build the Kindle binary first (cargo kbuild)
    --from-ci the binary main's CI built instead (GitHub CLI `gh`, signed in)
    --manual  also the checks that need a person (prompts on this computer)
    KINDLE_LOCK=/path/to/lockfile serialises ssh with other device users (flock).

It ends with a short summary in Chinese: the automatic checks, and what a person still has to
look at or do.
"""
import argparse
import hashlib
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import time
import urllib.request
import zipfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DEV_BIN = "/mnt/us/kpw6/opt-main/kpw6.e2e"
DEV_DIR = "/mnt/us/kpw6/e2e"
FIFO = "/var/tmp/kpw6-e2e-taps"
# Minutes a whole run is expected to take (not counting --build), said when it starts; the
# summary says how long it took.
EXPECTED_MIN = 15
# The quick check (--only quick): what is newest and most likely to differ on the Kindle.
QUICK_MIN = 4
QUICK = ["start", "quick reading", "quick end", "delete a book", "quit", "kindle ui back"]
# The 页码 row of the settings (its place in settings::ITEMS).
PAGENUM = 10
READTIME = 11
SHELFDELETE = 12
TAPS = 14
PROGRESS = 15
W, H = 1272, 1696


class Fail(Exception):
    pass


def setup_console():
    """Print the Chinese summary wherever it goes: a console takes it as it is (Python writes
    Unicode to the Windows console); a pipe or a file gets UTF-8 (on Windows it would get the
    ANSI code page, which has no ✓). Anything still not printable comes out as "?", never as an
    error at the end of a run."""
    for f in (sys.stdout, sys.stderr):
        if not hasattr(f, "reconfigure"):
            continue
        if f.isatty():
            f.reconfigure(errors="replace")
        else:
            f.reconfigure(encoding="utf-8", errors="replace")


REPO = "JJYYY-JJY/kpw6-reader"


def slurp(path):
    with open(path, "rb") as f:
        return f.read()


def build():
    """`cargo kbuild`. Its zig is the one on PATH, else the one pip installed (ziglang): where
    no `python3 -m ziglang` works (Windows has `py` and `python`), cargo-zigbuild is told where
    it is."""
    env = dict(os.environ)
    if not shutil.which("zig") and "CARGO_ZIGBUILD_ZIG_PATH" not in env:
        try:
            import ziglang
            zig = os.path.join(os.path.dirname(ziglang.__file__), "zig.exe" if os.name == "nt" else "zig")
            if os.path.exists(zig):
                env["CARGO_ZIGBUILD_ZIG_PATH"] = zig
        except ImportError:
            pass
    subprocess.run(["cargo", "kbuild"], cwd=ROOT, env=env, check=True)


def ci_binary(dest):
    """The Kindle binary of main's latest passing CI run (its kindle-build artifact), into
    `dest`: for a computer that cannot build it (or would rather not)."""
    gh = shutil.which("gh")
    if not gh:
        raise Fail("没装 GitHub CLI（gh）：装好并 gh auth login 后再用 --from-ci，或者用 --build 自己编")
    run = subprocess.run([gh, "run", "list", "--repo", REPO, "--workflow", "CI", "--branch", "main", "--status", "success",
                          "--limit", "1", "--json", "databaseId,headSha"], capture_output=True, text=True)
    runs = json.loads(run.stdout or "[]") if run.returncode == 0 else []
    if not runs:
        raise Fail(f"没找到 main 上通过的 CI：{run.stderr.strip() or '（gh 没装或没登录？）'}")
    run_id, sha = str(runs[0]["databaseId"]), runs[0]["headSha"]
    os.makedirs(dest, exist_ok=True)
    path = os.path.join(dest, "kpw6")
    if os.path.exists(path):
        os.remove(path)
    got = subprocess.run([gh, "run", "download", run_id, "--repo", REPO, "--name", "kpw6-armv7", "--dir", dest], capture_output=True, text=True)
    if got.returncode != 0 or not os.path.exists(path):
        raise Fail(f"下载 CI 编好的程序失败：{got.stderr.strip()}")
    print(f"      CI 编好的程序：main {sha[:7]}", flush=True)
    return path


# What each step is called in the summary.
NAMES = {
    "start": "启动",
    "ranking + swipe": "排行榜和滑动翻页",
    "comic": "漫画详情和评论",
    "fav, author, tag, download": "收藏、作者、标签、下载",
    "read + back": "阅读、放大、书签、跳页",
    "next chapter": "下一话",
    "continue": "继续阅读",
    "categories": "分类",
    "local shelf": "本地书架",
    "shelf search + finished + journal": "书架搜索、读完标记、进度日志",
    "long reading": "长时间阅读的内存",
    "delete a book": "书架上删书（只删自己拷进去的那本）",
    "settings": "设置",
    "downloads": "下载",
    "wifi off and on": "Wi-Fi 关了再开",
    "search": "哔咔搜索",
    "login screen": "登录界面",
    "quit": "退出",
    "kindle ui back": "Kindle 界面恢复",
    "crop pages": "裁边、黑边、跨页中缝",
    "touch by hand": "手指点按和滑动",
    "quick reading": "翻页耗时、亮度、暖光、反色、跳到…",
    "quick end": "最后一本的结尾提示、继续阅读、阅读时长",
}

# What a person looks at after the quick check.
QUICK_MANUAL = [
    ("看截图", "打开输出文件夹里的截图",
     "page-inverted、page-inverted-turned：黑底白画，翻页后残影多不多；toc-jump：第 2 卷标成灰色；menu-back-chapter：反色那一行最右边有“回到 第 1 卷 / 第 N 页”；"
     "last-page-note：底下有“读完了”；home-folder-done：继续阅读写着“读完了”，下面一行“今天读了…”，标题旁有时间和电量；"
     "delete-ask：确认删除不在手指按的地方；kindle-home：是 Kindle 自己的主页"),
]

# What only a person can check: (name, what to do, how to know it is right).
MANUAL = [
    ("手指点按和滑动", "跑的时候加 --manual，按电脑上的提示用手指点一下、滑一下", "脚本会看到翻页并记成通过"),
    ("下载时插 USB", "测完后拔掉 USB，在哔咔里开始下载一部漫画，再插上电脑选“传输文件”，过一会儿拔掉",
     "插着时不死机，拔掉后下载接着走，已下载里能看"),
    ("看截图", "打开输出文件夹里的截图",
     "shelf-finished：第 10 卷标着“读完”；last-page-note：底下有“读完了：这是这个文件夹的最后一本”；home-folder-done：继续阅读写着“读完了”；home：标题旁有时间和电量，和 Kindle 自己显示的电量差不多（书架、列表、漫画页的标题后面也有）；toc-jump：第12話标成灰色，顶上写“没有第 12.5 话，最近的是…”；comic-jump：第30話标成灰色，列表上面写“第30話”；home-ltr：继续阅读下面有一行小字“今天读了…”；delete-ask：写着书名、文件夹、大小，确认删除不在手指按的地方；page-inverted、page-inverted-turned：黑底白画，翻页后残影多不多（多的话告诉我，反色时多刷新几次）；kindle-home：是 Kindle 自己的主页；page-*：没有残影、白边裁得对；"
     "crop-*：前 9 页画面一样大、第 9 页左边没有黑条、最后两张各是跨页的完整一半"),
]


# The crop book (tools/gen_testpages.py crop_pages): where its spread's pages meet.
CROP_FOLD = 1860
CROP_PAGES = [f"crop{k:02d}.png" for k in range(1, 11)]


def crops(text):
    """The "crop NAME PART/PARTS: X Y W H of W H" lines of a run: (name, part) → (x, y, w, h)."""
    got = {}
    for m in re.finditer(r"^crop (\S+) (\d+)/\d+: (\d+) (\d+) (\d+) (\d+) of \d+ \d+$", text, re.M):
        got[(m.group(1), int(m.group(2)))] = tuple(int(m.group(k)) for k in range(3, 7))
    return got


def crop_check(first, second):
    """The crop book read twice (`kpw6 sim`, the same --state): (ok, what was seen). The second
    time its 9 pages share one size (the typical box learned the first time; a page number or a
    short last row no longer changes it), page 9's dark scan edge is cut, and the spread is
    split at its gap (60 px right of its middle), each half a whole page."""
    a, b = crops(first), crops(second)
    pages = [(n, 1) for n in CROP_PAGES[:9]]
    if any(p not in a or p not in b for p in pages) or (CROP_PAGES[9], 2) not in b:
        return False, f"不是每页都有裁剪记录：第一次 {len(a)} 个，第二次 {len(b)} 个"
    sizes = [b[p][2:] for p in pages]
    w0, h0 = sizes[0]
    if any(abs(w - w0) > 2 or abs(h - h0) > 2 for w, h in sizes):
        return False, "第二次各页大小不一样：" + "、".join(f"{w}×{h}" for w, h in sizes)
    if len({s[1] for s in (a[p][2:] for p in pages)}) < 2:
        return False, "第一次各页就一样大：样页里的页码没起作用"
    x9 = b[(CROP_PAGES[8], 1)][0]
    if x9 < 40:
        return False, f"第 9 页的扫描黑边没裁掉（从 x={x9} 起）"
    halves = [b[(CROP_PAGES[9], k)] for k in (1, 2)]
    right = next((r for r in halves if r[0] >= CROP_FOLD - 5), None)
    left = next((r for r in halves if r[0] < CROP_FOLD - 5), None)
    if not right or not left or right[0] > CROP_FOLD + 10 or left[0] + left[2] < CROP_FOLD - 10:
        return False, f"跨页没拆在中缝（{CROP_FOLD}）：{halves}"
    return True, f"9 页都是 {w0}×{h0}，黑边页从 x={x9} 起，跨页拆在 {right[0]}"


def summary(results, steps, numbers, manual_done, out_dir, quick=False):
    """The summary in Chinese: automatic checks (passed, failed, not run), the numbers worth
    knowing, then what a person still has to look at or do (`quick`: of the quick check)."""
    lines = ["", "== kpw6 真机检查（快速）==" if quick else "== kpw6 真机检查 =="]
    ran = {name for name, _, _ in results}
    ok = sum(1 for _, good, _ in results if good)
    lines.append(f"自动检查：{len(steps)} 项，通过 {ok} 项" + ("" if ok == len(steps) else f"，没过 {len(steps) - ok} 项"))
    for name, good, info in results:
        label = NAMES.get(name, name)
        lines.append(f"  {'✓' if good else '✗'} {label}" + (f"（{info}）" if good else f"：{info.splitlines()[0] if info else ''}"))
    for name, _ in steps:
        if name not in ran:
            lines.append(f"  - {NAMES.get(name, name)}：没跑（前面一项没过）")
    if numbers:
        lines.append("数字：")
        lines.extend(f"  {k}：{v}" for k, v in numbers.items())
    left = [m for m in (QUICK_MANUAL if quick else MANUAL) if m[0] not in manual_done]
    if left:
        lines.append("需要人看或动手：")
        for i, (name, do, right) in enumerate(left, 1):
            lines.append(f"  {i}. {name}：{do}。对的话：{right}。")
    lines.append(f"截图和日志在 {out_dir}")
    return "\n".join(lines)


def ssh(cmd, data=None, timeout=120):
    argv = ["ssh", "kindle", cmd]
    lock = os.environ.get("KINDLE_LOCK")
    if lock:
        argv = ["flock", lock] + argv
    r = subprocess.run(argv, input=data, capture_output=True, timeout=timeout)
    return r.returncode, r.stdout, r.stderr.decode(errors="replace")


def out(cmd, timeout=120):
    rc, o, e = ssh(cmd, timeout=timeout)
    if rc != 0:
        raise Fail(f"{cmd!r} failed ({rc}): {e.strip()}")
    return o.decode(errors="replace")


def shelf_tar(gen):
    """A test shelf (as a tar): a series folder of three CBZ volumes, an image folder, a broken
    file. Built from the generated test pages."""
    pages = ["page_tall.jpg", "dark.jpg", "spread.jpg", "scan.jpg", "color.jpg", "page_tall.webp"]
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w") as t:
        def add(name, data):
            info = tarfile.TarInfo(name)
            info.size = len(data)
            t.addfile(info, io.BytesIO(data))
        for vol, n in (("第 1 卷", 6), ("第 2 卷", 4), ("第 10 卷", 3)):
            z = io.BytesIO()
            with zipfile.ZipFile(z, "w", zipfile.ZIP_STORED) as zf:
                for k in range(n):
                    p = pages[k % len(pages)]
                    zf.write(os.path.join(gen, p), f"{k + 1:03d}.{p.rsplit('.', 1)[1]}")
            add(f"系列 A/{vol}.cbz", z.getvalue())
        for k, p in enumerate(["page_tall.jpg", "strip.jpg", "dark.jpg"]):
            add(f"图片书 第1话/{k + 1:02d}.{p.rsplit('.', 1)[1]}", slurp(os.path.join(gen, p)))
        add("坏的.cbz", b"not a zip")
    return buf.getvalue()


def upload(path):
    data = slurp(path)
    want = hashlib.md5(data).hexdigest()
    have = out(f"md5sum {DEV_BIN} 2>/dev/null || true").split(" ")[0]
    if have != want:
        rc, _, e = ssh(f"cat > {DEV_BIN}.tmp && chmod +x {DEV_BIN}.tmp && mv {DEV_BIN}.tmp {DEV_BIN}", data=data, timeout=300)
        have = out(f"md5sum {DEV_BIN}").split(" ")[0]
        if rc != 0 or have != want:
            raise Fail(f"upload failed: {e.strip()}")


def idle_use(secs):
    """CPU ticks (1/100 s) and context switches of the running app over `secs`, after 3 s for
    work already started (pages decoded ahead, covers) to finish."""
    time.sleep(3)
    def sample():
        # The app itself (its command name), not the kpw6-run.sh shell that started it.
        # (busybox pgrep -x looks at the full path the shell started it by).
        cmd = ("for d in /proc/[0-9]*; do [ \"$(cat $d/comm 2>/dev/null)\" = kpw6.e2e ] && p=${d#/proc/} && break; done; "
               "[ -n \"$p\" ] || { echo no app; exit 1; }; cut -d' ' -f14,15 /proc/$p/stat; "
               "cat /proc/$p/task/*/status | awk '/ctxt_switches/ {s += $2} END {print s}'; ls /proc/$p/task | wc -l")
        a, b, n = out(cmd).split("\n")[:3]
        return sum(map(int, a.split())), int(b), int(n)
    t0, c0, _ = sample()
    time.sleep(secs)
    t1, c1, threads = sample()
    # One ssh sample costs the app nothing: it only reads /proc.
    return {"cpu_ticks": t1 - t0, "wakeups_per_s": round((c1 - c0) / secs, 2), "threads": threads}


class App:
    def __init__(self, shots):
        self.shots = shots
        self.n = 0

    def log(self):
        return out(f"cat {DEV_DIR}/ui.log 2>/dev/null || true")

    def wait(self, pattern, timeout=30, after=0):
        """Wait until the app's log has a line matching `pattern` beyond character `after`."""
        end = time.time() + timeout
        while time.time() < end:
            text = self.log()
            m = re.search(pattern, text[after:], re.M)
            if m:
                return text, after + m.end()
            time.sleep(0.4)
        raise Fail(f"timed out waiting for /{pattern}/; log tail:\n" + "\n".join(self.log().splitlines()[-15:]))

    def mark(self):
        return len(self.log())

    def menu_hits(self):
        text = self.log()
        last = text.rfind("menu-hit Quit ")
        return {m.group(1): tuple(map(int, m.group(2, 3, 4, 5))) for m in re.finditer(r"^menu-hit (.+) (\d+) (\d+) (\d+) (\d+)$", text[last:], re.M)}

    def marks_hits(self):
        text = self.log()
        last = text.rfind("menu marks ")
        return {m.group(1): tuple(map(int, m.group(2, 3, 4, 5))) for m in re.finditer(r"^marks-hit (.+) (\d+) (\d+) (\d+) (\d+)$", text[last:], re.M)}

    def toc_hits(self):
        text = self.log()
        last = text.rfind("menu toc ")
        return {m.group(1): tuple(map(int, m.group(2, 3, 4, 5))) for m in re.finditer(r"^toc-hit (.+) (\d+) (\d+) (\d+) (\d+)$", text[last:], re.M)}

    def tap_pad(self, name):
        text = self.log()
        last = text.rfind("menu pad ")
        h = {m.group(1): tuple(map(int, m.group(2, 3, 4, 5))) for m in re.finditer(r"^pad-hit (.+) (\d+) (\d+) (\d+) (\d+)$", text[last:], re.M)}
        if name not in h:
            raise Fail(f"no {name} on the keypad; have {sorted(h)}")
        x, y, w, hh = h[name]
        at = self.mark()
        self.tap(x + w // 2, y + hh // 2)
        return at

    def tap_toc(self, name):
        h = self.toc_hits()
        if name not in h:
            raise Fail(f"no {name} in the chapter list; have {sorted(h)}")
        x, y, w, hh = h[name]
        self.tap(x + w // 2, y + hh // 2)

    def tap_menu(self, name):
        h = self.menu_hits()
        if name not in h:
            raise Fail(f"no {name} in the menu; have {sorted(h)}")
        x, y, w, hh = h[name]
        self.tap(x + w // 2, y + hh // 2)

    def open_menu(self):
        at = self.mark()
        self.tap(W // 2, H // 2)
        text, _ = self.wait(r"^menu page ", after=at)
        # The clock and the battery, on the Kindle's own time zone and power supply.
        if not re.search(r"^menu page .* status \d{1,2}:\d\d · (电量|充电) \d{1,3}%( · 记得充电)?$", text[at:], re.M):
            raise Fail("menu status line: " + re.findall(r"^menu page .*$", text[at:], re.M)[-1])
        time.sleep(0.2)

    def hits(self):
        text = self.log()
        last = text.rfind("screen ")
        return {m.group(1): tuple(map(int, m.group(2, 3, 4, 5))) for m in re.finditer(r"^hit (.+) (\d+) (\d+) (\d+) (\d+)$", text[last:], re.M)}

    def send(self, line):
        rc, _, e = ssh(f"timeout 5 sh -c 'echo \"{line}\" > {FIFO}'")
        if rc != 0:
            raise Fail(f"tap fifo: {e.strip() or rc} (app not running?)")

    def tap(self, x, y):
        self.send(f"tap {x} {y}")

    def tap_act(self, name, screen=None):
        h = self.hits()
        # Settings come in tabs: a row not on the one shown is on another.
        tabs = sorted(k for k in h if k.startswith("SettingsTab("))
        for tab in tabs if name not in h else []:
            x, y, w, hh = h[tab]
            at = self.mark()
            self.tap(x + w // 2, y + hh // 2)
            self.wait(r"^settings tab \S+$", after=at)
            self.wait(r"^screen settings$", after=at)
            h = self.hits()
            if name in h:
                break
        if name not in h:
            raise Fail(f"no {name} on screen; have {sorted(h)}")
        x, y, w, hh = h[name]
        at = self.mark()
        self.tap(x + w // 2, y + hh // 2)
        if screen:
            self.wait(rf"^screen {screen}$", after=at)

    def shot(self, name):
        self.n += 1
        dest = os.path.join(self.shots, f"{self.n:02d}-{name}.png")
        rc, png, e = ssh(f"{DEV_BIN} fbshot /var/tmp/kpw6-e2e.png && cat /var/tmp/kpw6-e2e.png; rm -f /var/tmp/kpw6-e2e.png")
        if rc != 0 or not png.startswith(b"\x89PNG"):
            raise Fail(f"fbshot: {e.strip()}")
        with open(dest, "wb") as f:
            f.write(png)
        return dest


def main(argv=None):
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", default=os.path.join(ROOT, "target/armv7-unknown-linux-musleabihf/release/kpw6"))
    ap.add_argument("--host", default="192.168.15.201")
    ap.add_argument("--port", type=int, default=8765)
    ap.add_argument("--out", default=os.path.join(ROOT, "target", "e2e"))
    ap.add_argument("--only", choices=["quick", "idle", "start", "queue", "resume"], help="quick: about 4 min, the newest and most hardware-bound checks (start and exit, battery, warm light, inverted refresh, page turns, then the rest); idle: with --secs 60, a slow download keeps the app up past it (about 4 min); start: start and quit (startup timing); queue: queued downloads move on while reading; resume: downloads left at quit go on at the next start")
    ap.add_argument("--build", action="store_true", help="build the Kindle binary first (cargo kbuild)")
    ap.add_argument("--from-ci", action="store_true", help="use the binary main's CI built (needs the GitHub CLI, signed in)")
    ap.add_argument("--manual", action="store_true", help="also the checks that need a person's hands")
    ap.add_argument("--keep", action="store_true", help="keep the test folder and binary on the Kindle")
    ap.add_argument("--turns", type=int, default=200, help="page turns of the long reading check")
    a = ap.parse_args(argv)
    setup_console()
    expected = QUICK_MIN if a.only == "quick" else EXPECTED_MIN
    if a.only in (None, "quick"):
        print(f"kpw6 真机检查{'（快速）' if a.only else ''}：预计约 {expected} 分钟{'（先编译，另算）' if a.build else ''}", flush=True)
    started = time.time()
    if a.build:
        build()
    if a.from_ci:
        try:
            a.bin = ci_binary(os.path.join(ROOT, "target", "ci-kpw6"))
        except Fail as e:
            print(e, flush=True)
            sys.exit(1)
    if not os.path.exists(a.bin):
        print(f"没有 Kindle 版程序：{a.bin}（加 --build 先编，或者 --from-ci 用 CI 编好的）", flush=True)
        sys.exit(1)
    os.makedirs(a.out, exist_ok=True)
    for f in os.listdir(a.out):
        if f.endswith(".png"):
            os.remove(os.path.join(a.out, f))
    if not all(os.path.exists(os.path.join(ROOT, "testdata", "generated", f)) for f in ("page_tall.jpg", "crop10.png")):
        subprocess.run([sys.executable, "-I", os.path.join(ROOT, "tools/gen_testpages.py")], check=True)
    server = subprocess.Popen([sys.executable, "-I", os.path.join(ROOT, "tools/fake_pica.py"), "--host", a.host, "--port", str(a.port)], stdout=subprocess.PIPE)
    server.stdout.readline()
    results = []
    steps = []
    numbers = {}
    manual_done = set()
    app = App(a.out)

    def step(name, fn):
        t0 = time.time()
        try:
            fn()
            results.append((name, True, f"{time.time() - t0:.1f}s"))
        except Fail as e:
            results.append((name, False, str(e)))
            raise

    # The screen taken over by this check's app (kpw6-run.sh started): only then is the rescue
    # at the end this check's to run.
    took = []
    try:
        if out("lipc-get-prop com.lab126.powerd state").strip() != "active":
            raise Fail("Kindle 没醒：先点亮屏幕再跑")
        # Downloads wait for the Kindle's Wi-Fi (the fake server is reached over USB all the same).
        if out("cat /sys/class/net/wlan0/operstate 2>/dev/null || echo none").strip() != "up":
            raise Fail("Kindle 的 Wi-Fi 没连上：先连上 Wi-Fi 再跑")
        # The user's own kpw6 up (reading): left alone, as the rescue at the end would close it.
        if "lock" in out("ls /var/tmp/kpw6/ 2>/dev/null || true").split():
            raise Fail("kpw6 正在运行：先在 Kindle 上退出阅读器再跑")
        light0 = out("lipc-get-prop com.lab126.powerd flIntensity").strip()
        warm0 = out("lipc-get-prop com.lab126.powerd currentAmberLevel 2>/dev/null; true").strip()
        wifi0 = out("lipc-get-prop com.lab126.cmd wirelessEnable").strip()
        upload(a.bin)
        out(f"rm -rf {DEV_DIR} && mkdir -p {DEV_DIR}/shelf && printf TOKEN > {DEV_DIR}/token && rm -f {FIFO} && mkfifo {FIFO}")
        rc, _, e = ssh(f"tar -C {DEV_DIR}/shelf -xf -", data=shelf_tar(os.path.join(ROOT, "testdata", "generated")), timeout=300)
        if rc != 0:
            raise Fail(f"shelf upload: {e.strip()}")
        env = f"KPW6_PICA_DIR={DEV_DIR} KPW6_PICA_API=http://{a.host}:{a.port}/ KPW6_TAP_FIFO={FIFO} KPW6_SHELF={DEV_DIR}/shelf APP_SIGNALS=1"
        secs = 60 if a.only == "idle" else 600

        def launch(log=">"):
            took.append(time.time())
            out(f"cd / && {env} setsid sh /mnt/us/kpw6/kpw6-run.sh {DEV_BIN} pica ui --state {DEV_DIR}/progress.txt --secs {secs} {log} {DEV_DIR}/ui.log 2>&1 < /dev/null &")

        launch()

        def start():
            app.wait(r"^screen home$")
            app.wait(r"^hit Fav ")
            app.shot("home")
            # The battery beside the title: what the app read (the raw value, the file), and the
            # file where KOReader reads it on this model, read here too, both for the summary.
            text, end = app.wait(r"^battery (none|\d+% .*)$")
            line = text[text.rfind("\n", 0, end) + 1 : end]
            raw = out("cat /sys/class/power_supply/bd71827_bat/capacity /sys/class/power_supply/bd71827_bat/status"
                      " 2>/dev/null | tr '\\n' ' '; true").strip()
            got = "读不到" if line == "battery none" else line.removeprefix("battery ")
            numbers["电量"] = f"应用读到 {got}；bd71827_bat 里是 {raw or '（没有这个文件）'}"
            print(f"      battery: {numbers['电量']}", flush=True)

        def ranking():
            at = app.mark()
            app.tap_act('Rank("H24")', "list")
            time.sleep(2)  # covers
            app.shot("rank")
            # The screen's covers go up together: one refresh (two if one is slow), not six.
            ups = [int(n) for n in re.findall(r"^covers: (\d+) in one refresh", app.log()[at:], re.M)]
            print(f"      cover refreshes: {ups}", flush=True)
            if not ups or len(ups) > 2 or sum(ups) < 6:
                raise Fail(f"cover refreshes for 6 rows: {ups}")
            # The next screen's 3 covers are fetched while this one is up (the fake's are large:
            # wait for them), so turning shows them with the rows, no second refresh.
            deadline = time.time() + 30
            while sum(int(n) for n in re.findall(r"^covers ahead: (\d+)$", app.log()[at:], re.M)) < 3:
                if time.time() > deadline:
                    raise Fail("the next screen's covers were not fetched ahead")
                time.sleep(0.3)
            at = app.mark()
            app.send(f"swipe {W - 200} 900 200 900")
            app.wait(r"^screen list$", after=at)
            if "Open(6)" not in app.hits():
                raise Fail("swipe did not turn to the second screen")
            time.sleep(1.5)
            late = re.findall(r"^covers: (\d+) in one refresh", app.log()[at:], re.M)
            print(f"      second screen covers after the turn: {late}", flush=True)
            if late:
                raise Fail(f"the second screen's covers came after the turn: {late}")
            app.shot("rank-2")

        def comic_page():
            app.tap_act("Open(6)", "comic")
            time.sleep(1)
            app.shot("comic")
            # Comments (comic 7: 27, one hidden, the oldest pinned and so on the first page too; two
            # server pages): a screen at a time to the end, the second page loaded on the way; then
            # back to the comic.
            at = app.mark()
            app.tap_act("Comments", "comments")
            app.wait(r"^comments c0+7 page 1/2 \(21 of 27\)$", after=at)
            app.shot("comments")
            # The newest comment (27th) has 3 replies: they open under it; back to the comments.
            at2 = app.mark()
            app.tap_act("Replies(1)", "comments")
            app.wait(r"^replies m070027 page 1/1 \(3 of 3\)$", after=at2)
            app.shot("replies")
            app.tap_act("Back", "comments")
            for k in range(20):
                if "Next" not in app.hits():
                    break
                app.tap_act("Next", "comments")
            else:
                raise Fail("comments never end")
            app.wait(r"^comments c0+7 page 2/2 \(5 more\)$", after=at)
            app.shot("comments-end")
            app.tap_act("Prev", "comments")
            app.tap_act("Back", "comic")

        def comic_extras():
            # Favourite on, then off again (the fake server keeps the state).
            for want in ("true", "false"):
                at = app.mark()
                app.tap_act("ToggleFav")
                _, pos = app.wait(rf"^favourite c0\S+ {want}$", after=at)
                app.wait(r"^screen comic$", after=pos)
                # Only the button changed: only it goes up, without a flash.
                text, end = app.wait(r"^present \d+ \d+ \d+ \d+ flash=\w+$", after=pos)
                x, y, w, h, flash = re.match(r"present (\d+) (\d+) (\d+) (\d+) flash=(\w+)", text[text.rfind("\n", 0, end) + 1 : end]).groups()
                if flash != "false" or int(w) * int(h) * 10 > W * H:
                    raise Fail(f"收藏 redrew {w}x{h} at {x},{y}, flash={flash}")
                if want == "true":
                    print(f"      收藏 toggle: {w}x{h} at {x},{y}", flush=True)
            # 喜欢, the same way.
            for want in ("true", "false"):
                at = app.mark()
                app.tap_act("ToggleLike")
                _, pos = app.wait(rf"^like c0\S+ {want}$", after=at)
                app.wait(r"^screen comic$", after=pos)
                if want == "true":
                    app.shot("liked")
            # The author's comics and a tag's, each then back.
            app.tap_act("Author", "list")
            app.shot("author")
            app.tap_act("Back", "comic")
            # Whoever uploaded comic 7 also uploaded 1, 4 and 10.
            app.tap_act("Uploader", "list")
            opened = sorted(k for k in app.hits() if k.startswith("Open("))
            if opened != ["Open(0)", "Open(1)", "Open(2)", "Open(3)"]:
                raise Fail(f"uploader's comics: {opened}")
            app.shot("uploader")
            app.tap_act("Back", "comic")
            tag = next((k for k in app.hits() if k.startswith("Tag(")), None)
            if not tag:
                raise Fail(f"no tag chips; have {sorted(app.hits())}")
            app.tap_act(tag, "list")
            app.tap_act("Back", "comic")
            # Download every chapter (2 of 12 pages); the button goes and the chapters get marks.
            # (Images come slowly until the second comic is queued: the first is still going.)
            server = f"http://{a.host}:{a.port}"
            urllib.request.urlopen(f"{server}/__rate?bps=300000", timeout=5).read()
            try:
                at = app.mark()
                app.tap_act("Download")
                app.wait(r"^download c00000000000000000000007 started \(2 chapters\)$", after=at)
                # Another comic meanwhile waits its turn, then downloads by itself.
                app.tap_act("Back", "list")
                app.tap_act("Open(8)", "comic")
                at2 = app.mark()
                app.tap_act("Download", "comic")
                app.wait(r"^download c00000000000000000000009 queued \(1 ahead\)$", after=at2)
                app.shot("comic-queued")
            finally:
                urllib.request.urlopen(f"{server}/__rate?bps=4000000", timeout=5).read()
            _, pos = app.wait(r"^download c00000000000000000000007 2/2 chapters, 0 failed, 24 pages, done$", after=at, timeout=180)
            _, pos = app.wait(r"^download c00000000000000000000009 started \(1 chapters\)$", after=pos, timeout=30)
            app.wait(r"^download c00000000000000000000009 1/1 chapters, 0 failed, 12 pages, done$", after=pos, timeout=180)
            app.tap_act("Back", "list")
            app.tap_act("Open(6)", "comic")
            time.sleep(0.5)
            app.shot("comic-downloaded")
            if "Download" in app.hits():
                raise Fail("download button still there after every chapter is in")
            n = out(f"ls {DEV_DIR}/cache/c00000000000000000000007/1 {DEV_DIR}/cache/c00000000000000000000007/2 | grep -c '^0'").strip()
            if n != "24":
                raise Fail(f"{n} pages in the cache, want 24")

        def light_steps(pages):
            """With the reading menu open (a book of `pages` files): the front light a step up and
            back, the warm light a step and back (put back even if this fails half way), then 反色
            on, a page turned so, and off. Leaves the menu closed."""
            m = app.menu_hits()
            if "Light(1)" in m:
                at = app.mark()
                app.tap_menu("Light(1)")
                app.wait(r"^light (\d+) -> ", after=at)
                time.sleep(0.5)
                at = app.mark()
                app.tap_menu("Light(-1)")
                app.wait(r"^light (\d+) -> ", after=at)
            # Warm light: one step and back, read from powerd each time; left as it was even if
            # this fails half way (and once more at the end of the check).
            text = app.log()
            seen = re.findall(r"^menu warmth (None|Some\(\((\d+), (\d+)\)\))$", text, re.M)
            if not seen or seen[-1][0] == "None":
                numbers["暖光"] = f"菜单里没有暖光（powerd 的 currentAmberLevel 是 {warm0 or '读不到'}）"
            else:
                v, top = int(seen[-1][1]), int(seen[-1][2])
                there, back = ("Warm(1)", "Warm(-1)") if v < top else ("Warm(-1)", "Warm(1)")
                try:
                    at = app.mark()
                    app.tap_menu(there)
                    text, end = app.wait(rf"^warmth {v} -> (\d+)$", after=at)
                    nv = int(re.search(r"(\d+)$", text[:end]).group(1))
                    now = out("lipc-get-prop com.lab126.powerd currentAmberLevel").strip()
                    if nv == v or now != str(nv):
                        raise Fail(f"warm light {v} -> {nv}, powerd says {now}")
                    time.sleep(0.3)
                    at = app.mark()
                    app.tap_menu(back)
                    app.wait(rf"^warmth {nv} -> {v}$", after=at)
                    numbers["暖光"] = f"原来 {v}/{top}，调到 {nv}（powerd 读回 {now}），已改回 {v}"
                finally:
                    if out("lipc-get-prop com.lab126.powerd currentAmberLevel").strip() != str(v):
                        ssh(f"lipc-set-prop -i com.lab126.powerd currentAmberLevel {v}")
            # 反色 from the menu (still open): the page shown again light on dark (with a flash),
            # then back.
            at = app.mark()
            app.tap_menu("Invert")
            _, pos = app.wait(r"^invert on$", after=at)
            app.wait(rf"^page \d+(\.\d)?/{pages} .* flash=true ", after=pos)
            time.sleep(0.5)
            app.shot("page-inverted")
            # A page turned while inverted (no flash of its own): what ghosting looks like.
            at = app.mark()
            app.tap(150, 900)
            app.wait(rf"^page \d+(\.\d)?/{pages} ", after=at)
            time.sleep(0.5)
            app.shot("page-inverted-turned")
            if "invert=on" not in out(f"cat {DEV_DIR}/settings.txt"):
                raise Fail("反色 switched in the menu was not kept")
            app.open_menu()
            at = app.mark()
            app.tap_menu("Invert")
            app.wait(r"^invert off$", after=at)

        def read():
            h = app.hits()
            first = next(k for k in h if k.startswith("Read("))
            server = f"http://{a.host}:{a.port}"
            # Page 2 (page_big.jpg; the download step fetched it, so it goes first) comes 6 s
            # late: turning to it says it is downloading, and of two quick taps the second (made
            # while it came) is dropped, not a skipped page.
            out(f"rm -f {DEV_DIR}/cache/c00000000000000000000007/1/0002.*")
            urllib.request.urlopen(f"{server}/__hold?path=/page_big.jpg&ms=6000", timeout=5).read()
            try:
                at = app.mark()
                start = at
                app.tap_act(first)
                app.wait(r"^page 1/12 ", after=at)
                at = app.mark()
                app.tap(150, 900)
                time.sleep(0.3)
                app.tap(150, 900)
                app.wait(r"^page 2 loading$", after=at)
                app.wait(r"^page 2/12 ", after=at)
                app.wait(r"^slow page: 1 taps made meanwhile dropped$", after=at)
                time.sleep(1.5)
                if re.search(r"^page 3(\.\d)?/12 ", app.log()[at:], re.M):
                    raise Fail("a tap made while page 2 was coming turned on to page 3")
                app.shot("page2")
            finally:
                urllib.request.urlopen(f"{server}/__hold?path=&ms=0", timeout=5).read()
            for k in range(2):
                at = app.mark()
                app.tap(150, 900)  # left = next page (manga order)
                app.wait(r"^page \d+(\.\d)?/12 ", after=at)
                time.sleep(0.3)
            app.shot("page-after-3")
            # A long press: that part of the page twice as large; a swipe moves the view; a tap
            # goes back to the page, where it was.
            at = app.mark()
            app.send(f"hold {W // 4} {H // 3} 800")
            text, end = app.wait(r"^zoom \d+\.\d+ at \d+,\d+ \(\d+ ms \+ refresh \d+ ms\)$", after=at)
            print("      " + text[text.rfind("\n", 0, end) + 1 : end], flush=True)
            time.sleep(0.3)
            app.shot("zoom")
            at = app.mark()
            app.send(f"swipe {W // 2} {H * 3 // 4} {W // 2} {H // 4}")
            text, end = app.wait(r"^zoom pan to \d+,\d+ ", after=at)
            print("      " + text[text.rfind("\n", 0, end) + 1 : end], flush=True)
            time.sleep(0.3)
            app.shot("zoom-pan")
            at = app.mark()
            app.tap(W // 2, H // 2)
            app.wait(r"^zoom off$", after=at)
            app.wait(r"^page \d+(\.\d)?/12 ", after=at)
            # Menu: jump to page 10 with the progress bar (manga order: page 1 at the right).
            app.open_menu()
            app.shot("menu")
            bx, by, bw, bh = app.menu_hits()["Bar"]
            at = app.mark()
            app.tap(round(40 + (1 - 9 / 11) * (W - 80 - 1)), by + bh // 2)
            app.wait(r"^page 10/12 ", after=at)
            # With this chapter in, the next one is fetched ahead: its list and first 3 pages.
            app.wait(r"^prefetched \S+ chapter 2 \(3 pages\)$", after=start, timeout=60)
            # 回到第 N 页: back to the page before the jump, then to page 10 again.
            app.open_menu()
            at = app.mark()
            app.tap_menu("Back")
            text, end = app.wait(r"^menu back \d+$", after=at)
            before = int(text[text.rfind(" ", 0, end) + 1 : end])
            app.wait(rf"^page {before}/12 ", after=at)
            app.open_menu()
            at = app.mark()
            app.tap_menu("Back")
            app.wait(r"^menu back 10$", after=at)
            app.wait(r"^page 10/12 ", after=at)
            # 换 in the menu: this comic reads left to right, from the same page; then back.
            for want in ("ltr", "rtl"):
                app.open_menu()
                x, y, w, h = app.menu_hits()["Direction"]
                at = app.mark()
                app.tap(x + w // 2, y + h // 2)
                app.wait(rf"^direction {want} for pica:c0+7$", after=at)
                app.wait(r"^page 10/12 ", after=at)
                if want == "ltr":
                    app.open_menu()
                    app.shot("menu-ltr")
                    at = app.mark()
                    app.tap(W // 2, H // 2)
                    app.wait(r"^page 10/12 ", after=at)
            # 加书签 in the menu marks this page (the menu stays open), 删书签 takes it away.
            for want in ("on", "off"):
                app.open_menu()
                at = app.mark()
                app.tap_menu("Mark")
                app.wait(rf"^mark page 10 {want}$", after=at)
                if want == "on":
                    app.shot("menu-marked")
                    # 书签 1 lists it; picking it (the page read) closes the menu on the page.
                    at = app.mark()
                    app.tap_menu("Marks")
                    app.wait(r"^menu marks 1/1$", after=at)
                    time.sleep(0.3)
                    app.shot("marks")
                    x, y, w, h = app.marks_hits()["Pick(0)"]
                    at = app.mark()
                    app.tap(x + w // 2, y + h // 2)
                    app.wait(r"^page 10/12 ", after=at)
                    continue
                at = app.mark()
                app.tap(W // 2, H // 2)
                app.wait(r"^page 10/12 ", after=at)
            # A tap between the bars just closes it.
            app.open_menu()
            at = app.mark()
            app.tap(W // 2, H // 2)
            app.wait(r"^page 10/12 ", after=at)
            # Left alone on a page, the app sleeps: CPU time and wakeups over 20 s.
            idle = idle_use(20)
            print(f"      idle on a page: {idle}", flush=True)
            if idle["cpu_ticks"] > 10 or idle["wakeups_per_s"] > 1:
                raise Fail(f"busy while idle: {idle}")
            at = app.mark()
            app.tap(W // 2, 40)  # top middle = back
            app.wait(r"^screen comic$", after=at)
            app.shot("comic-after-read")

        def next_chapter():
            # Back to home, open comic 1 (45 chapters) from favourites, read to the end of a chapter.
            app.tap_act("Back", "list")
            app.tap_act("Back", "home")
            app.tap_act("Fav", "list")
            app.tap_act("Open(0)", "comic")
            h = app.hits()
            if "Next" not in h:
                raise Fail("45 chapters should need more than one screen")
            at = app.mark()
            app.tap_act("Read(1)")
            app.wait(r"^reading c0\S+ chapter 1 ", after=at)
            for k in range(16):
                if k == 12:
                    # Chapter 2's first page is made ahead once chapter 1 is in.
                    app.wait(r"^warm c0\S+/2/\S+ \(\d+ ms\)$", after=at, timeout=40)
                app.tap(150, 900)
                time.sleep(0.5)
            _, pos = app.wait(r"^reading c0\S+ chapter 2 ", after=at, timeout=40)
            text, end = app.wait(r"^page 1/12 ", after=pos)
            line = text[text.rfind("\n", 0, end) + 1 : text.find("\n", end)]
            if "[warm]" not in line:
                raise Fail(f"chapter 2 page 1 was not made ahead: {line}")
            app.shot("chapter2")
            # Menu: previous chapter, then next again.
            app.open_menu()
            at = app.mark()
            app.tap_menu("Chapter(false)")
            _, pos = app.wait(r"^reading c0\S+ chapter 1 ", after=at)
            app.wait(r"^page 1/12 ", after=pos)
            app.open_menu()
            at = app.mark()
            app.tap_menu("Chapter(true)")
            _, pos = app.wait(r"^reading c0\S+ chapter 2 ", after=at)
            app.wait(r"^page 1/12 ", after=pos)
            # Front light: one step up and back down (left as it was).
            app.open_menu()
            light_steps(12)
            app.open_menu()
            # The chapter list: the second screen, then a chapter from it.
            at = app.mark()
            app.tap_menu("Toc")
            _, pos = app.wait(r"^menu toc 1/(\d+)$", after=at)
            time.sleep(0.3)
            app.shot("toc")
            # 跳到…: 12.5 typed on the keypad; no 第12.5話, so the nearest (第12話, the earlier
            # of two as near) is marked on its screen, not opened.
            at = app.mark()
            app.tap_toc("Jump")
            app.wait(r'^menu pad ""$', after=at)
            for key, shown in (("Digit('1')", "1"), ("Digit('2')", "12"), ("Dot", "12."), ("Digit('5')", "12.5")):
                t = app.tap_pad(key)
                app.wait(rf'^menu pad "{re.escape(shown)}"$', after=t)
            app.shot("toc-pad")
            app.tap_pad("Go")
            app.wait(r"^menu toc jump 12\.5 -> Nearest\(11\) 没有第 12\.5 话，最近的是“第12話”$", after=at)
            app.wait(r"^menu toc 1/", after=at)
            time.sleep(0.3)
            app.shot("toc-jump")
            if "Pick(11)" not in app.toc_hits():
                raise Fail(f"the chapter found is not on the screen shown: {sorted(app.toc_hits())}")
            at = app.mark()
            app.tap_toc("Screen(true)")
            app.wait(r"^menu toc 2/", after=at)
            time.sleep(0.3)
            picks = sorted((int(k[5:-1]) for k in app.toc_hits() if k.startswith("Pick(")))
            at = app.mark()
            app.tap_toc(f"Pick({picks[0]})")
            _, pos = app.wait(rf"^reading c0\S+ chapter {picks[0] + 1} ", after=at)
            app.wait(r"^page 1/12 ", after=pos)
            last_chapter[0] = picks[0] + 1
            # A few pages in, so 继续阅读 has a page to name.
            for k in range(3):
                at = app.mark()
                app.tap(150, 900)
                app.wait(r"^page \d+(\.\d)?/12 ", after=at)
                time.sleep(0.3)
            # Back from the menu leaves the reader.
            app.open_menu()
            at = app.mark()
            app.tap_menu("Quit")
            app.wait(r"^screen comic$", after=at)

        last_chapter = [2]  # the chapter read last (the list step changes it)

        def resume():
            app.tap_act("Back", "list")
            at = app.mark()
            app.tap_act("Back", "home")
            if "Continue" not in app.hits():
                raise Fail("no 继续阅读 on the home screen")
            # The card says the chapter and page it will open on.
            text, end = app.wait(rf"^home 继续阅读 · 第 {last_chapter[0]} 话 · (\d+)/(\d+) 页$", after=at)
            card = re.search(r"(\d+)/(\d+) 页$", text[text.rfind("\n", 0, end) + 1 : end]).groups()
            app.shot("home-continue")
            # 最近阅读: the comic just read, first.
            app.tap_act("Recent", "list")
            if "Open(0)" not in app.hits():
                raise Fail(f"最近阅读 is empty: {sorted(app.hits())}")
            app.shot("recent")
            app.tap_act("Back", "home")
            at = app.mark()
            app.tap_act("Continue")
            app.wait(rf"^reading c0\S+ chapter {last_chapter[0]} ", after=at)
            text, end = app.wait(r"^resuming at file \d+/\d+$", after=at)
            opened = re.search(r"(\d+)/(\d+)$", text[text.rfind("\n", 0, end) + 1 : end]).groups()
            print(f"      card {card[0]}/{card[1]}, opened {opened[0]}/{opened[1]}", flush=True)
            if card != opened:
                raise Fail(f"card says page {card}, opened {opened}")
            # Offline, a page not yet downloaded cannot be shown: on to the next chapter (only its
            # first 3 pages are in), then its page 12 by the progress bar. An error page says
            # so; back online, the same way again shows it.
            server = f"http://{a.host}:{a.port}"
            urllib.request.urlopen(f"{server}/__down?on=1", timeout=5).read()
            try:
                app.open_menu()
                at = app.mark()
                app.tap_menu("Chapter(true)")
                _, pos = app.wait(rf"^reading c0\S+ chapter {last_chapter[0] + 1} ", after=at)
                app.wait(r"^page 1/12 ", after=pos)
                app.open_menu()
                bx, by, bw, bh = app.menu_hits()["Bar"]
                at = app.mark()
                app.tap(40, by + bh // 2)  # manga order: the last page at the left end
                app.wait(r"^page 12 failed$", after=at, timeout=60)
                time.sleep(0.3)
                app.shot("page-failed")
            finally:
                urllib.request.urlopen(f"{server}/__down?on=0", timeout=5).read()
            at = app.mark()
            app.tap(150, 900)
            app.wait(r"^page 12/12 ", after=at, timeout=60)
            at = app.mark()
            app.tap(W // 2, 40)
            app.wait(r"^screen comic$", after=at)

        def categories():
            app.tap_act("Back", "home")
            # The menus sleep too while nothing loads.
            idle = idle_use(15)
            print(f"      idle on the home screen: {idle}", flush=True)
            if idle["cpu_ticks"] > 10 or idle["wakeups_per_s"] > 1:
                raise Fail(f"busy while idle: {idle}")
            # No network: favourites as last seen (opened in the chapter step), and a comic in it.
            urllib.request.urlopen(f"http://{a.host}:{a.port}/__down?on=1", timeout=5).read()
            try:
                at = app.mark()
                app.tap_act("Fav", "list")
                app.wait(r"^list 我的收藏 offline \(20 comics, saved \d\d-\d\d \d\d:\d\d\)$", after=at)
                if "Sort" in app.hits() or sum(k.startswith("Open(") for k in app.hits()) < 5:
                    raise Fail(f"offline favourites: {sorted(app.hits())}")
                app.shot("fav-offline")
                app.tap_act("Open(0)", "comic")
                app.tap_act("Back", "list")
                app.tap_act("Back", "home")
            finally:
                urllib.request.urlopen(f"http://{a.host}:{a.port}/__down?on=0", timeout=5).read()
            # Every comic, newest first (the fake server lists 12 down to 1), then most liked.
            app.tap_act("All", "list")
            if sum(k.startswith("Open(") for k in app.hits()) < 5:
                raise Fail(f"all comics: {sorted(app.hits())}")
            at = app.mark()
            app.tap_act("Sort", "list")
            app.wait(r"^sort da$", after=at)
            app.tap_act("Back", "home")
            app.tap_act("Cats", "cats")
            app.shot("cats")
            app.tap_act('Cat("全彩")', "list")
            # The order chip cycles 最新 → 最旧 → 最多爱心 → 最多观看 → 最新.
            for s in ["da", "ld", "vd", "dd"]:
                at = app.mark()
                app.tap_act("Sort", "list")
                app.wait(rf"^sort {s}$", after=at)
                if s == "ld":
                    app.shot("cat-by-likes")
            app.tap_act("Back", "cats")
            # Comic 1 (first in the 24-hour ranking) has 45 chapters. Had it 40 when last read,
            # the list says 5 are new.
            app.tap_act("Back", "home")
            out(f"""cd {DEV_DIR} && awk -F'\\t' -v OFS='\\t' '$1 == "c00000000000000000000001" {{ $5 = 40 }} 1' recent.tsv > recent.tmp && mv recent.tmp recent.tsv""")
            # 追更 (all of 我的收藏: the fake's 25 are comics 1–12): only comic 1 has new ones.
            at = app.mark()
            app.tap_act("Updates", "list")
            app.wait(r"^updates: 1 of 12 favourites$", after=at)
            app.wait(r"^new chapters c00000000000000000000001 \+5$", after=at)
            if sorted(k for k in app.hits() if k.startswith("Open(")) != ["Open(0)"]:
                raise Fail(f"追更: {sorted(app.hits())}")
            app.shot("updates")
            # 下载新话: comic 1's 5 new chapters go into the download queue (then stopped here:
            # 20 MB a chapter on the fake), and the chip goes.
            at = app.mark()
            app.tap_act("DownloadUpdates")
            app.wait(r"^updates download: 1 comics, 5 chapters$", after=at)
            app.wait(r"^download c0+1 started \(5 chapters\)$", after=at)
            app.wait(r"^screen list$", after=at)
            if "DownloadUpdates" in app.hits():
                raise Fail("下载新话 still there with everything on its way")
            app.tap_act("Open(0)", "comic")
            at = app.mark()
            app.tap_act("Download", "comic")
            app.wait(r"^download c0+1 stopped$", after=at)
            app.tap_act("Back", "list")
            at = app.mark()
            app.tap_act("Back", "home")
            # Home's 追更 says how many have new chapters.
            app.wait(r"^updates on home: 1$", after=at)
            app.shot("home-updates")
            at = app.mark()
            app.tap_act('Rank("H24")', "list")
            app.wait(r"^new chapters c00000000000000000000001 \+5$", after=at)
            # 倒序 shows the newest first; 正序 again from the first.
            app.tap_act("Open(0)", "comic")
            if "EpsOrder" not in app.hits():
                raise Fail(f"no 正序/倒序 for 45 chapters: {sorted(app.hits())}")
            for want, newest in (("newest first", True), ("oldest first", False)):
                at = app.mark()
                app.tap_act("EpsOrder")
                _, pos = app.wait(rf"^eps order {want}$", after=at)
                app.wait(r"^screen comic$", after=pos)
                if ("Read(45)" in app.hits()) != newest:
                    raise Fail(f"{want}: {sorted(k for k in app.hits() if k.startswith('Read('))}")
                if newest:
                    app.shot("eps-newest-first")
            # 跳到…: 30 on the keypad; the list moves to 第30話's screen and marks it, not opened.
            at = app.mark()
            app.tap_act("JumpEp", "comic")
            app.wait(r'^eps pad ""$', after=at)
            for key in ("Digit('3')", "Digit('0')"):
                app.tap_act(f"PadKey({key})", "comic")
            app.shot("comic-pad")
            app.tap_act("PadKey(Go)", "comic")
            app.wait(r"^eps jump 30 -> Exact\(29\) 第30話$", after=at)
            if "Read(30)" not in app.hits():
                raise Fail(f"第30話 is not on the screen shown: {sorted(k for k in app.hits() if k.startswith('Read('))}")
            app.shot("comic-jump")
            app.tap_act("Back", "list")
            app.tap_act("Back", "home")
            app.tap_act("Cats", "cats")
            # 随机本子, the first tile: a batch, and 换一批 brings another.
            app.tap_act("Random", "list")
            first = sorted(k for k in app.hits() if k.startswith("Open("))
            if len(first) < 5:
                raise Fail(f"随机本子: {sorted(app.hits())}")
            at = app.mark()
            app.tap_act("Sort", "list")
            app.wait(r"^random 12 comics$", after=at)
            app.shot("random")
            app.tap_act("Back", "cats")
            app.tap_act("Back", "home")
            # 骑士榜: the three uploaders; the second one's four comics.
            app.tap_act("Knights", "list")
            rows = sorted(k for k in app.hits() if k.startswith("Open("))
            if rows != ["Open(0)", "Open(1)", "Open(2)"]:
                raise Fail(f"骑士榜 rows: {rows}")
            app.shot("knights")
            app.tap_act("Open(1)", "list")
            rows = sorted(k for k in app.hits() if k.startswith("Open("))
            if rows != ["Open(0)", "Open(1)", "Open(2)", "Open(3)"]:
                raise Fail(f"an uploader from 骑士榜: {rows}")
            app.tap_act("Back", "list")
            app.tap_act("Back", "home")

        def local_shelf():
            app.tap_act("Shelf", "list")
            time.sleep(1)
            app.shot("shelf")
            h = app.hits()
            if sorted(k for k in h if k.startswith("Open(")) != ["Open(0)", "Open(1)", "Open(2)"]:  # series, images, broken
                raise Fail(f"shelf rows: {sorted(h)}")
            app.tap_act("Open(0)", "list")  # the series folder
            time.sleep(1)
            app.shot("shelf-series")
            # Volume 1 (6 files, one a spread), then on to volume 2 from the menu.
            at = app.mark()
            app.tap_act("Open(0)")
            _, pos = app.wait(r"^reading local 第 1 卷 \(6 files\)$", after=at)
            app.wait(r"^page 1/6 ", after=pos)
            for _ in range(2):
                at = app.mark()
                app.tap(150, 900)
                app.wait(r"^page \d+(\.\d)?/6 ", after=at)
            # Volume 2's first page is made ahead while volume 1 is read.
            app.wait(r"^warm 第 2 卷\.cbz:\S+ \(\d+ ms\)$", after=pos)
            app.open_menu()
            at = app.mark()
            app.tap_menu("Chapter(true)")
            _, pos = app.wait(r"^reading local 第 2 卷 \(4 files\)$", after=at)
            text, end = app.wait(r"^page 1/4 ", after=pos)
            line = text[text.rfind("\n", 0, end) + 1 : text.find("\n", end)]
            if "[warm]" not in line:
                raise Fail(f"volume 2 page 1 was not made ahead: {line}")
            app.open_menu()
            at = app.mark()
            app.tap_menu("Quit")
            app.wait(r"^screen list$", after=at)
            time.sleep(0.5)
            app.shot("shelf-after-read")
            prog = out(f"cat {DEV_DIR}/progress.txt {DEV_DIR}/progress.txt.journal 2>/dev/null")
            if "第 1 卷.cbz" not in prog or "第 2 卷.cbz" not in prog:
                raise Fail("no shelf progress saved")
            # The image folder: its second file is a long strip, read one screen at a time.
            app.tap_act("Back", "list")
            at = app.mark()
            app.tap_act("Open(1)")
            _, pos = app.wait(r"^reading local 图片书 第1话 \(3 files\)$", after=at)
            app.wait(r"^page 1/3 ", after=pos)
            for want in ("2.1", "2.2", "2.3"):
                at = app.mark()
                app.tap(150, 900)
                app.wait(rf"^page {re.escape(want)}/3 ", after=at)
            app.shot("strip")
            app.open_menu()
            at = app.mark()
            app.tap_menu("Quit")
            app.wait(r"^screen list$", after=at)
            # A broken file says so instead of crashing.
            at = app.mark()
            app.tap_act("Open(2)")
            app.wait(r"^screen message$", after=at)
            app.tap_act("Back", "list")
            # 最近读: the image book (read last) first, then the series; 名称 again after (kept in
            # shelf-sort.txt, and the next run starts by name).
            at = app.mark()
            app.tap_act("Sort", "list")
            text, end = app.wait(r"^shelf recent: .+$", after=at)
            order = text[text.rfind("\n", 0, end) + 1 : end].split(": ", 1)[1].split(" | ")
            print(f"      shelf by 最近读: {order}", flush=True)
            if order != ["图片书 第1话", "系列 A", "坏的"]:
                raise Fail(f"shelf by 最近读: {order}")
            app.shot("shelf-recent")
            # 新拷入: the first time, every book was there already (the order by name); a book
            # copied in now, with an old modified time as from Windows, comes first.
            at = app.mark()
            app.tap_act("Sort", "list")
            text, end = app.wait(r"^shelf arrived: .+$", after=at)
            first = text[text.rfind("\n", 0, end) + 1 : end].split(": ", 1)[1].split(" | ")
            print(f"      shelf by 新拷入: {first}", flush=True)
            out(f"cp '{DEV_DIR}/shelf/系列 A/第 1 卷.cbz' {DEV_DIR}/shelf/新拷入的书.cbz && touch -d '2001-01-01' {DEV_DIR}/shelf/新拷入的书.cbz")
            at = app.mark()
            app.tap_act("Back", "home")
            app.tap_act("Shelf", "list")
            text, end = app.wait(r"^shelf arrived: .+$", after=at)
            order = text[text.rfind("\n", 0, end) + 1 : end].split(": ", 1)[1].split(" | ")
            print(f"      shelf by 新拷入, a book copied in: {order}", flush=True)
            if order != ["新拷入的书"] + first:
                raise Fail(f"shelf by 新拷入: {order}")
            out(f"rm -f {DEV_DIR}/shelf/新拷入的书.cbz")
            at = app.mark()
            app.tap_act("Sort", "list")
            app.wait(r"^sort name$", after=at)
            at = app.mark()
            app.tap_act("Back", "home")
            # The image book was read last: 继续阅读 on the home screen is that book now, and
            # opens it where it was left (its folder behind it).
            app.wait(r"^home 继续阅读 · 本地 · 2/3$", after=at)
            app.shot("home-local")
            at = app.mark()
            app.tap_act("Continue")
            _, pos = app.wait(r"^reading local 图片书 第1话 \(3 files\)$", after=at)
            app.wait(r"^resuming at file 2/3$", after=pos)
            app.open_menu()
            at = app.mark()
            app.tap_menu("Quit")
            app.wait(r"^screen list$", after=at)
            app.tap_act("Back", "home")

        def settings():
            # Switch to left-to-right: the home hint changes and a right-side tap turns forward.
            app.tap_act("Settings", "settings")
            app.shot("settings")
            # The gray-scale test page, then a tap anywhere back to the settings.
            app.tap_act("Calib", "calib")
            app.shot("calib")
            at = app.mark()
            app.tap(W // 2, 1500)
            app.wait(r"^screen settings$", after=at)
            h = app.hits()
            toggles = sorted((k for k in h if k.startswith("Toggle(")), key=lambda k: h[k][1])
            if len(toggles) < 6:
                raise Fail(f"settings rows: {toggles}")
            at = app.mark()
            app.tap_act("Toggle(5)", "settings")
            app.wait(r"^setting direction=ltr$", after=at)
            # 页码 on: the page shows "2/3" in its corner.
            at = app.mark()
            app.tap_act(f"Toggle({PAGENUM})", "settings")
            app.wait(r"^setting pagenum=on$", after=at)
            # 点按翻页 → 单手: a tap on the left turns forward too (left is back in LTR otherwise).
            at = app.mark()
            app.tap_act(f"Toggle({TAPS})", "settings")
            app.wait(r"^setting taps=forward$", after=at)
            # 进度线 on: a thin line along the bottom says how far into the book.
            at = app.mark()
            app.tap_act(f"Toggle({PROGRESS})", "settings")
            app.wait(r"^setting progress=on$", after=at)
            at = app.mark()
            app.tap_act("Back", "home")
            # Books and chapters were read in the steps before: how long, on the home screen.
            text, end = app.wait(r"^home time 今天读了 .+ · 近 7 天 .+$", after=at)
            numbers["阅读时长"] = text[text.rfind("\n", 0, end) + 1 : end].removeprefix("home time ")
            app.shot("home-ltr")
            # (继续阅读 is the local image book now: read last in the shelf step.)
            at = app.mark()
            app.tap_act("Continue")
            _, pos = app.wait(r"^resuming at file 2/3$", after=at)
            app.wait(r"^page 2\.3/3 ", after=pos)
            app.wait(r"^page number 2/3$", after=pos)
            app.wait(r"^progress line \d+%$", after=pos)
            app.shot("page-number")
            at = app.mark()
            app.tap(150, 900)  # left: back in LTR, but forward one-handed
            app.wait(r"^page 2\.4/3 ", after=at)
            at = app.mark()
            app.tap(W // 2, 40)
            app.wait(r"^screen list$", after=at)
            app.tap_act("Back", "home")
            app.tap_act("Settings", "settings")
            at = app.mark()
            app.tap_act("Toggle(5)", "settings")
            app.wait(r"^setting direction=rtl$", after=at)
            at = app.mark()
            app.tap_act(f"Toggle({PAGENUM})", "settings")
            app.wait(r"^setting pagenum=clock$", after=at)
            at = app.mark()
            app.tap_act(f"Toggle({PAGENUM})", "settings")
            app.wait(r"^setting pagenum=off$", after=at)
            at = app.mark()
            app.tap_act(f"Toggle({TAPS})", "settings")
            app.wait(r"^setting taps=sides$", after=at)
            at = app.mark()
            app.tap_act(f"Toggle({PROGRESS})", "settings")
            app.wait(r"^setting progress=off$", after=at)
            # 阅读时长 off: the home screen leaves the line out; then on again.
            at = app.mark()
            app.tap_act(f"Toggle({READTIME})", "settings")
            app.wait(r"^setting readtime=off$", after=at)
            at = app.mark()
            app.tap_act("Back", "home")
            if "home time " in app.log()[at:]:
                raise Fail("阅读时长 off, and the home screen still says how long was read")
            app.tap_act("Settings", "settings")
            at = app.mark()
            app.tap_act(f"Toggle({READTIME})", "settings")
            app.wait(r"^setting readtime=on$", after=at)
            saved = out(f"cat {DEV_DIR}/settings.txt")
            if "direction=rtl" not in saved or "sharpen=0.5" not in saved:
                raise Fail(f"settings.txt: {saved!r}")
            # Image quality: the next one, kept in net.conf and sent with the next request; then
            # round to 原图 again.
            at = app.mark()
            app.tap_act("Net(0)", "settings")
            app.wait(r"^setting quality=high$", after=at)
            conf = out(f"cat {DEV_DIR}/net.conf")
            if "quality=high" not in conf:
                raise Fail(f"net.conf: {conf!r}")
            app.tap_act("Back", "home")
            app.tap_act('Rank("D7")', "list")
            stats = json.loads(urllib.request.urlopen(f"http://{a.host}:{a.port}/stats", timeout=5).read())
            if stats.get("quality") != "high":
                raise Fail(f"image-quality sent: {stats.get('quality')!r}")
            app.tap_act("Back", "home")
            app.tap_act("Settings", "settings")
            app.shot("settings-quality")
            for want in ("medium", "low", "original"):
                at = app.mark()
                app.tap_act("Net(0)", "settings")
                app.wait(rf"^setting quality={want}$", after=at)
            # 屏蔽分类: hide 全彩 (comic 12 of the fake server's 12 has it); 最新 leaves it out;
            # then show it again.
            app.tap_act("BlockCats", "cats")
            at = app.mark()
            app.tap_act('Block("全彩")', "cats")
            app.wait(r"^block 全彩 on$", after=at)
            app.shot("block-cats")
            app.tap_act("Back", "settings")
            app.tap_act("Back", "home")
            at = app.mark()
            app.tap_act("All", "list")
            app.wait(r"^hidden 1 of 12 comics$", after=at)
            first = sum(k.startswith("Open(") for k in app.hits())
            app.tap_act("Next", "list")
            second = sum(k.startswith("Open(") for k in app.hits())
            if first + second != 11 or "Next" in app.hits():
                raise Fail(f"最新 with 全彩 hidden: {first} + {second}, {sorted(app.hits())}")
            app.tap_act("Back", "home")
            app.tap_act("Settings", "settings")
            app.tap_act("BlockCats", "cats")
            at = app.mark()
            app.tap_act('Block("全彩")', "cats")
            app.wait(r"^block 全彩 off$", after=at)
            app.tap_act("Back", "settings")
            app.tap_act("Back", "home")

        def downloads():
            # A download finishing while 已下载 is open: the list follows it. (Comic 3 has one
            # chapter; its pages come slowly, so the list is open before it is done.)
            server = f"http://{a.host}:{a.port}"
            urllib.request.urlopen(f"{server}/__rate?bps=300000", timeout=5).read()
            try:
                app.tap_act('Rank("H24")', "list")
                app.shot("rank-read")  # comics read before say how far
                app.tap_act("Open(2)", "comic")
                at = app.mark()
                app.tap_act("Download", "comic")
                app.wait(r"^download c00000000000000000000003 started \(1 chapters\)$", after=at)
                app.tap_act("Back", "list")
                app.tap_act("Back", "home")
                app.tap_act("Cached", "list")
                opened = app.mark()
                if re.search(r"^download c0+3 .*, done$", app.log()[at:], re.M):
                    raise Fail("comic 3 was done before 已下载 opened")
                app.shot("cached-downloading")
            finally:
                urllib.request.urlopen(f"{server}/__rate?bps=4000000", timeout=5).read()
            _, pos = app.wait(r"^download c00000000000000000000003 1/1 chapters, 0 failed, 12 pages, done$", after=opened, timeout=120)
            app.wait(r"^cached list refreshed$", after=pos, timeout=10)
            app.wait(r"^screen list$", after=pos, timeout=10)
            app.tap_act("Back", "home")
            # 已下载: the comics in the cache with sizes; 删除 asks once, then deletes.
            app.tap_act("Cached", "list")
            app.shot("cached")
            before = out(f"ls {DEV_DIR}/cache").split()
            if "Delete(0)" not in app.hits():
                raise Fail(f"no 删除 on 已下载; cache has {before}")
            at = app.mark()
            app.tap_act("Delete(0)", "list")
            if "deleted cache" in app.log()[at:]:
                raise Fail("deleted on the first tap")
            app.shot("cached-confirm")
            at = app.mark()
            app.tap_act("Delete(0)", "list")
            text, pos = app.wait(r"^deleted cache (\S+)$", after=at)
            gone = re.findall(r"^deleted cache (\S+)$", text[at:pos], re.M)[-1]
            after = out(f"ls {DEV_DIR}/cache").split()
            if gone not in before or gone in after or len(after) != len(before) - 1:
                raise Fail(f"cache before {before}, after {after}, deleted {gone}")
            app.tap_act("Back", "home")
            # A long press on a chapter downloads that chapter alone (comic 2: 3 chapters).
            app.tap_act('Rank("H24")', "list")
            app.tap_act("Open(1)", "comic")
            x, y, w, h = app.hits()["Read(2)"]
            at = app.mark()
            app.send(f"hold {x + w // 2} {y + h // 2} 800")
            app.wait(r"^download c0+2 chapter 2 asked$", after=at)
            app.wait(r"^download c0+2 started \(1 chapters\)$", after=at)
            app.wait(r"^download c0+2 1/1 chapters, 0 failed, 12 pages, done$", after=at, timeout=120)
            if "reading c0" in app.log()[at:]:
                raise Fail("the long press opened the chapter")
            app.wait(r"^screen comic$", after=at)
            app.shot("comic-ep-downloaded")
            got = sorted(d for d in out(f"ls {DEV_DIR}/cache/c00000000000000000000002").split() if d.isdigit())
            if got != ["2"]:
                raise Fail(f"chapters in the cache after the long press: {got}")
            # Back on the list, its row says one chapter of it is on the Kindle.
            at = app.mark()
            app.tap_act("Back", "list")
            app.wait(r"^row c0+2: .*已下载? 1(/3)?( |$)", after=at)
            app.shot("rank-downloaded")
            app.tap_act("Back", "home")

        def search():
            # Pinyin: "manhua" + its first candidate (the word 漫画); then letters: "test".
            app.tap_act("Search", "search")
            for c in "manhua":
                app.tap_act(f"Key('{c}')", "search")
            app.shot("search-pinyin")
            app.tap_act("Pick(0)", "search")
            app.wait(r'^search text "漫画" py ""$')
            at = app.mark()
            app.tap_act("DoSearch", "list")
            app.wait(r"^search 漫画$", after=at)
            if sum(k.startswith("Open(") for k in app.hits()) < 5:
                raise Fail(f"search results: {sorted(app.hits())}")
            app.tap_act("Back", "search")
            app.tap_act("ClearText", "search")
            app.tap_act("ToggleCn", "search")
            for c in "test":
                app.tap_act(f"Key('{c}')", "search")
            app.wait(r'^search text "test" py ""$')
            app.shot("search-typed")
            app.tap_act("DoSearch", "list")
            app.wait(r"^search test$")
            h = app.hits()
            if sum(k.startswith("Open(") for k in h) < 5:
                raise Fail(f"search results: {sorted(h)}")
            app.shot("search-results")
            app.tap_act("Back", "search")
            h = app.hits()
            if 'SearchWord("test")' not in h or 'SearchWord("漫画")' not in h:
                raise Fail("the searches are not in 最近搜过")
            app.tap_act('SearchWord("测试漫画")', "list")
            app.tap_act("Open(0)", "comic")
            app.tap_act("Back", "list")
            app.tap_act("Back", "search")
            app.tap_act("Back", "home")

        def login():
            # The token stops working: the hint offers 登录. On the sign-in screen, keys go to the
            # field tapped, and the log has only lengths. Nothing is sent (返回, not 登录).
            server = f"http://{a.host}:{a.port}"
            # 打卡 from the home screen's header (the fake account has not checked in today).
            app.tap_act("Punch", "home")
            app.wait(r"^punch in: ok$")
            if "Punch" in app.hits():
                raise Fail("打卡 still offered after it was done")
            # Settings: the account row leads to the sign-in screen.
            app.tap_act("Settings", "settings")
            app.tap_act("Login", "login")
            app.tap_act("Back", "settings")
            app.tap_act("Back", "home")
            urllib.request.urlopen(f"{server}/__auth?ok=0", timeout=5).read()
            at = app.mark()
            try:
                app.tap_act("Fav", "message")
                app.tap_act("Login", "login")
                for c in "kpw6@example.com":
                    app.tap_act(f"Key('{c}')")
                app.wait(r"^login email 16 chars, password 0 chars$")
                # Each change of layout is waited for (a fresh "screen login" with its keys),
                # and each count after a mark, so no wait passes on an earlier line.
                app.tap_act("LoginField(true)", "login")
                app.tap_act("Shift", "login")
                at2 = app.mark()
                app.tap_act("Key('a')")
                app.wait(r"^login email 16 chars, password 1 chars$", after=at2)
                app.tap_act("Symbols", "login")
                at2 = app.mark()
                app.tap_act("Key('#')")
                app.wait(r"^login email 16 chars, password 2 chars$", after=at2)
                app.shot("login")
                if "kpw6@example" in app.log()[at:] or re.search(r"^tap Key\(", app.log()[at:], re.M):
                    raise Fail("the sign-in screen's typing shows in the log")
                app.tap_act("Back", "message")
                app.tap_act("Back", "home")
            finally:
                urllib.request.urlopen(f"{server}/__auth?ok=1", timeout=5).read()

        def quit_():
            # Home: what was read before 继续阅读's, a tile each; a tap reads on with it.
            at = app.mark()
            app.tap_act("Settings", "settings")
            app.tap_act("Back", "home")
            text, end = app.wait(r"^home before: .+$", after=at)
            before = text[text.rfind("\n", 0, end) + 1 : end].split(": ", 1)[1].split(" | ")
            print(f"      home 之前读的: {before}", flush=True)
            app.shot("home-before")
            at = app.mark()
            app.tap_act("Again(0)")
            app.wait(r"^page \d", after=at, timeout=60)
            at = app.mark()
            app.tap(W // 2, 40)
            app.wait(r"^screen (list|comic)$", after=at)
            app.tap_act("Back", "home")
            # 最近阅读's 清空: two taps; the list and where each comic was left are gone.
            app.tap_act("Recent", "list")
            if sum(k.startswith("Open(") for k in app.hits()) < 2:
                raise Fail(f"最近阅读: {sorted(app.hits())}")
            at = app.mark()
            app.tap_act("ClearRecent", "list")
            app.wait(r"^clear recent armed$", after=at)
            app.shot("recent-clear-armed")
            app.tap_act("ClearRecent", "list")
            app.wait(r"^recent cleared$", after=at)
            left = out(f"ls {DEV_DIR}").split()
            if "recent.tsv" in left or "last-ep.txt" in left or any(k.startswith("Open(") for k in app.hits()):
                raise Fail(f"after 清空: {left}, {sorted(app.hits())}")
            at = app.mark()
            app.tap_act("Back", "home")
            # The home screen's 之前读的 goes too.
            time.sleep(0.5)
            if "home before:" in app.log()[at:] or any(k.startswith("Again(") for k in app.hits()):
                raise Fail("之前读的 still on the home screen after 清空")
            app.tap_act("Quit")
            end = time.time() + 20
            while time.time() < end:
                if "lock" not in out("ls /var/tmp/kpw6/ 2>/dev/null || true").split():
                    return
                time.sleep(0.5)
            raise Fail("kpw6-run.sh did not finish after Quit")

        def idle_download():
            # The idle timeout (60 s here) waits for a download: comic 3, slowed to take longer
            # than that with no taps; then it counts from the end of the download.
            server = f"http://{a.host}:{a.port}"
            app.tap_act('Rank("H24")', "list")
            app.tap_act("Open(2)", "comic")
            urllib.request.urlopen(f"{server}/__rate?bps=100000", timeout=5).read()
            try:
                at = app.mark()
                app.tap_act("Download", "comic")
                t0 = time.time()
                _, pos = app.wait(r"^download c0+3 1/1 chapters, 0 failed, 12 pages, done$", after=at, timeout=400)
                took = time.time() - t0
            finally:
                urllib.request.urlopen(f"{server}/__rate?bps=4000000", timeout=5).read()
            print(f"      download took {took:.0f} s with no taps", flush=True)
            if took < 70:
                raise Fail(f"the download took only {took:.0f} s: slow it down to test the 60 s timeout")
            if re.search(r"^idle timeout", app.log()[at:pos], re.M):
                raise Fail("idle timeout during the download")
            t1 = time.time()
            app.wait(r"^idle timeout \(60s\)$", after=pos, timeout=100)
            after = time.time() - t1
            print(f"      idle timeout {after:.0f} s after it ended", flush=True)
            if after < 50:
                raise Fail(f"idle timeout only {after:.0f} s after the download")
            for _ in range(60):
                if "lock" not in out("ls /var/tmp/kpw6/ 2>/dev/null || true").split():
                    return
                time.sleep(0.5)
            raise Fail("kpw6-run.sh did not finish after the idle timeout")

        def queue_while_reading():
            # Comic 3 downloads (slowly), comic 4 waits behind it; then a chapter of comic 5 is
            # read. The queue moves on inside the reader: comic 4 starts with no screen between.
            server = f"http://{a.host}:{a.port}"
            app.tap_act('Rank("H24")', "list")
            app.tap_act("Open(2)", "comic")
            urllib.request.urlopen(f"{server}/__rate?bps=300000", timeout=5).read()
            try:
                app.tap_act("Download", "comic")
                app.wait(r"^download c0+3 started")
                app.tap_act("Back", "list")
                app.tap_act("Open(3)", "comic")
                at = app.mark()
                app.tap_act("Download", "comic")
                app.wait(r"^download c0+4 queued \(1 ahead\)$", after=at)
                app.tap_act("Back", "list")
                app.tap_act("Open(4)", "comic")
                first = next(k for k in app.hits() if k.startswith("Read("))
                at = app.mark()
                app.tap_act(first)
                _, pos = app.wait(r"^page 1/\d+ ", after=at, timeout=60)
            finally:
                urllib.request.urlopen(f"{server}/__rate?bps=4000000", timeout=5).read()
            text, end = app.wait(r"^download c0+4 started", after=pos, timeout=120)
            if re.search(r"^screen ", text[pos:end], re.M):
                raise Fail("comic 4 started only after the reader was left")
            print("      comic 4 started while reading", flush=True)
            at = app.mark()
            app.tap(W // 2, 40)  # top middle = back
            app.wait(r"^screen comic$", after=at)
            app.tap_act("Back", "list")
            app.tap_act("Back", "home")
            app.wait(r"^download c0+4 \d+/\d+ chapters, 0 failed, \d+ pages,? ?(done)?", after=end, timeout=120)
            app.wait(r"^download c0+4 .*done$", after=end, timeout=120)

        def downloads_resume():
            # Comic 3 downloading (slowly) and comic 4 queued when the app is quit: both are in
            # downloads.tsv, and the next start goes on with them by itself; once they are
            # through, the file is gone.
            server = f"http://{a.host}:{a.port}"
            app.tap_act('Rank("H24")', "list")
            app.tap_act("Open(2)", "comic")
            urllib.request.urlopen(f"{server}/__rate?bps=300000", timeout=5).read()
            try:
                app.tap_act("Download", "comic")
                app.wait(r"^download c0+3 started")
                app.tap_act("Back", "list")
                app.tap_act("Open(3)", "comic")
                at = app.mark()
                app.tap_act("Download", "comic")
                app.wait(r"^download c0+4 queued \(1 ahead\)$", after=at)
                app.tap_act("Back", "list")
                app.tap_act("Back", "home")
                at = app.mark()
                app.tap_act("Quit")
                app.wait(r"^quit armed: downloading$", after=at)
                app.tap_act("Quit")
                end = time.time() + 20
                while "lock" in out("ls /var/tmp/kpw6/ 2>/dev/null || true").split():
                    if time.time() > end:
                        raise Fail("kpw6-run.sh did not finish after Quit")
                    time.sleep(0.5)
                saved = [l.split("\t")[0] for l in out(f"cat {DEV_DIR}/downloads.tsv 2>/dev/null || true").splitlines()]
                print(f"      downloads.tsv after quit: {[s[-2:] for s in saved]}", flush=True)
                if len(saved) != 2 or not saved[0].endswith("03") or not saved[1].endswith("04"):
                    raise Fail(f"downloads.tsv: {saved}")
                at = app.mark()
                launch(">>")
                app.wait(r"^download c0+3 resumed \(\d+ chapters left\)$", after=at)
                app.wait(r"^download c0+4 resumed \(\d+ chapters left\)$", after=at)
                app.wait(r"^download c0+3 started", after=at)
                app.wait(r"^screen home$", after=at)
                # Home's last line says how far it is (the first progress line comes in 3 s).
                app.wait(r"^download c0+3 \d+/\d+ chapters", after=at)
                time.sleep(1)
                app.shot("home-downloading")
            finally:
                urllib.request.urlopen(f"{server}/__rate?bps=4000000", timeout=5).read()
            app.wait(r"^download c0+4 started", after=at, timeout=180)
            app.wait(r"^download c0+4 .*done$", after=at, timeout=180)
            time.sleep(1.5)
            left = out(f"ls {DEV_DIR}").split()
            if "downloads.tsv" in left:
                raise Fail("downloads.tsv still there with nothing downloading")

        def wifi_state():
            return out("cat /sys/class/net/wlan0/operstate 2>/dev/null || echo none").strip()

        def wifi(on, timeout=90):
            out(f"lipc-set-prop com.lab126.cmd wirelessEnable {1 if on else 0}")
            end = time.time() + timeout
            while (wifi_state() == "up") != on:
                if time.time() > end:
                    raise Fail(f"Wi-Fi did not come {'on' if on else 'off'} in {timeout} s (wlan0 {wifi_state()})")
                time.sleep(1)

        def saves(text):
            return [float(x) for x in re.findall(r"^progress saved (\d+\.\d)ms$", text, re.M)]

        def shelf_more():
            # The shelf's search: "xl", the initials of 系列 A.
            app.tap_act("Shelf", "list")
            app.tap_act("ShelfSearch", "search")
            app.tap_act("ClearText", "search")
            app.tap_act("ToggleCn", "search")
            for c in "xl":
                app.tap_act(f"Key('{c}')", "search")
            app.wait(r'^search text "xl" py ""$')
            at = app.mark()
            app.tap_act("DoSearch", "list")
            text, end = app.wait(r"^shelf search xl: (\d+) found$", after=at)
            found = int(re.findall(r"^shelf search xl: (\d+) found$", text[at:end], re.M)[-1])
            app.shot("shelf-search")
            if found < 1 or "Open(0)" not in app.hits():
                raise Fail(f"shelf search xl found {found}")
            app.tap_act("Back", "search")
            app.tap_act("Back", "list")
            # 第 10 卷 read to its last page: 读完 on the shelf, and the page turns went to the
            # journal, folded into the file once the book closed.
            app.tap_act("Open(0)", "list")
            at = app.mark()
            app.tap_act("Open(2)")
            _, pos = app.wait(r"^reading local 第 10 卷 \(3 files\)$", after=at)
            app.wait(r"^page 1/3 ", after=pos)
            for want in ("2", "3"):
                t = app.mark()
                app.tap(150, 900)
                app.wait(rf"^page {want}(\.\d)?/3 ", after=t)
            # The last book of the folder: a turn past its last page says so first.
            t = app.mark()
            app.tap(150, 900)
            app.wait(r"^end note$", after=t)
            app.shot("last-page-note")
            time.sleep(0.5)
            journal = out(f"cat {DEV_DIR}/progress.txt.journal 2>/dev/null || true")
            if "第 10 卷.cbz" not in journal:
                raise Fail("the page turns are not in the journal")
            app.open_menu()
            t = app.mark()
            app.tap_menu("Quit")
            app.wait(r"^screen list$", after=t)
            time.sleep(1)
            app.shot("shelf-finished")
            left = out(f"ls {DEV_DIR}").split()
            prog = out(f"cat {DEV_DIR}/progress.txt")
            line = next((l for l in prog.splitlines() if "第 10 卷.cbz" in l), "")
            if "progress.txt.journal" in left or line.split("\t")[1:2] != ["2"]:
                raise Fail(f"after closing: journal still there: {'progress.txt.journal' in left}, place: {line!r}")
            ms = saves(app.log()[at:])
            if not ms:
                raise Fail("no progress saved while reading")
            numbers["翻页存进度"] = f"中位 {sorted(ms)[len(ms) // 2]:.1f} 毫秒，最长 {max(ms):.1f} 毫秒（{len(ms)} 次）"
            app.tap_act("Back", "list")
            # The folder's last book was read last, to its end: 继续阅读 says so and opens the
            # folder.
            at = app.mark()
            app.tap_act("Back", "home")
            app.wait(r"^home 读完了 · 本地 · 点开回到文件夹$", after=at)
            app.shot("home-folder-done")
            at = app.mark()
            app.tap_act("Continue", "list")
            app.wait(r"^folder done$", after=at)
            app.tap_act("Back", "home")

        def shelf_delete():
            # 书架上删书 (off unless turned on): on, a long press on a book asks, and only 确认删除,
            # a while after, deletes. Tried on a book this check copies in itself, nothing else.
            app.tap_act("Settings", "settings")
            at = app.mark()
            app.tap_act(f"Toggle({SHELFDELETE})", "settings")
            app.wait(r"^setting shelfdelete=on$", after=at)
            app.tap_act("Back", "home")
            mine = f"{DEV_DIR}/shelf/要删的书.cbz"
            out(f"cp '{DEV_DIR}/shelf/系列 A/第 1 卷.cbz' '{mine}' && touch -d '2001-01-01' '{mine}'")
            before = out(f"ls {DEV_DIR}/shelf | wc -l").strip()
            app.tap_act("Shelf", "list")
            # By 新拷入 it is the first row.
            at = app.mark()
            app.tap_act("Sort", "list")
            app.tap_act("Sort", "list")
            text, end = app.wait(r"^shelf arrived: .+$", after=at)
            order = text[text.rfind("\n", 0, end) + 1 : end].split(": ", 1)[1].split(" | ")
            if order[0] != "要删的书":
                raise Fail(f"the book to delete is not first by 新拷入: {order}")

            def hold_first():
                x, y, w, hh = app.hits()["Open(0)"]
                at = app.mark()
                app.send(f"hold {x + w // 2} {y + hh // 2} 900")
                app.wait(r"^delete ask 要删的书\.cbz \(\d+ bytes\)$", after=at)
                app.wait(r"^screen delete$", after=at)

            hold_first()
            app.shot("delete-ask")
            app.tap_act("Back", "list")
            if out(f"test -f '{mine}' && echo here").strip() != "here":
                raise Fail("取消 deleted the book")
            hold_first()
            time.sleep(1.2)
            at = app.mark()
            app.tap_act("ConfirmDelete", "list")
            app.wait(r"^deleted 要删的书\.cbz$", after=at)
            after = out(f"ls {DEV_DIR}/shelf | wc -l").strip()
            if out(f"test -e '{mine}' && echo here").strip() or int(after) != int(before) - 1:
                raise Fail(f"after the delete: the book still there, or {before} files became {after}")
            at = app.mark()
            app.tap_act("Sort", "list")
            app.wait(r"^sort name$", after=at)
            app.tap_act("Back", "home")
            app.tap_act("Settings", "settings")
            at = app.mark()
            app.tap_act(f"Toggle({SHELFDELETE})", "settings")
            app.wait(r"^setting shelfdelete=off$", after=at)
            app.tap_act("Back", "home")

        def long_reading():
            # Volume 1 back and forth, a.turns page turns: how much memory the app holds before
            # and after, and how long each turn takes.
            app.tap_act("Shelf", "list")
            app.tap_act("Open(0)", "list")
            at = app.mark()
            app.tap_act("Open(0)")
            _, pos = app.wait(r"^reading local 第 1 卷 \(6 files\)$", after=at)
            app.wait(r"^page \d+(\.\d)?/6 ", after=pos)
            for k in range(a.turns):
                t = app.mark()
                # Five on, five back: never past the volume's ends.
                app.tap(150 if (k // 5) % 2 == 0 else W - 150, 900)
                app.wait(r"^page \d+(\.\d)?/6 ", after=t)
            text = app.log()[pos:]
            rss = [int(m) for m in re.findall(r"^page .* rss=(\d+)KB$", text, re.M)]
            total = [float(m) for m in re.findall(r"^page .* total=(\d+\.\d)ms ", text, re.M)]
            if len(rss) < 20:
                raise Fail(f"only {len(rss)} pages logged")
            first, last = sum(rss[:10]) // 10, sum(rss[-10:]) // 10
            numbers["长时间阅读"] = f"翻 {a.turns} 页，内存从 {first // 1024} MB 到 {last // 1024} MB，每页中位 {sorted(total)[len(total) // 2]:.0f} 毫秒"
            if last - first > 30 * 1024:
                raise Fail(f"memory grew from {first} KB to {last} KB over {a.turns} turns")
            if a.manual:
                # The finger on the real touch screen (no synthetic taps): one tap, one swipe.
                print("\n>>> 请在 Kindle 上用手指点一下屏幕左半边（翻到下一页），然后从左往右滑一下（翻回来）。60 秒内。", flush=True)
                t = app.mark()
                try:
                    _, e1 = app.wait(r"^page \d+(\.\d)?/6 ", after=t, timeout=60)
                    app.wait(r"^page \d+(\.\d)?/6 ", after=e1, timeout=60)
                    results.append(("touch by hand", True, "看到两次翻页"))
                except Fail:
                    results.append(("touch by hand", False, "60 秒内没看到两次翻页"))
                manual_done.add("手指点按和滑动")
            app.open_menu()
            t = app.mark()
            app.tap_menu("Quit")
            app.wait(r"^screen list$", after=t)
            app.tap_act("Back", "list")
            app.tap_act("Back", "home")

        def wifi_off_and_on():
            # Wi-Fi off, then a download: it waits for Wi-Fi rather than failing; on again, it
            # goes on to the end by itself.
            app.tap_act('Rank("H24")', "list")
            app.tap_act("Open(4)", "comic")
            wifi(False)
            try:
                at = app.mark()
                app.tap_act("Download", "comic")
                app.wait(r"^download waiting for Wi-Fi$", after=at, timeout=30)
                time.sleep(3)
                if re.search(r"^download c0+5 .*done$", app.log()[at:], re.M):
                    raise Fail("the download went on with Wi-Fi off")
                app.shot("download-no-wifi")
            finally:
                wifi(True)
            app.wait(r"^download c0+5 .*done$", after=at, timeout=180)
            app.tap_act("Back", "list")
            app.tap_act("Back", "home")

        def kindle_ui_back():
            # After the app: the Kindle's own processes go on again (none left stopped) and its
            # home screen is up.
            time.sleep(3)
            states = out("for n in awesome volumd; do for d in /proc/[0-9]*; do [ \"$(cat $d/comm 2>/dev/null)\" = $n ] && "
                         "echo $n $(cut -d' ' -f3 $d/stat); done; done").split("\n")
            stopped = [l for l in states if l.strip().endswith(" T")]
            if stopped:
                raise Fail(f"left stopped: {stopped}")
            if "lock" in out("ls /var/tmp/kpw6/ 2>/dev/null || true").split():
                raise Fail("kpw6-run.sh's lock left behind")
            app.shot("kindle-home")

        def crop_pages():
            # The crop book (no screen: `kpw6 sim`), read twice with its own places: one size
            # for its pages the second time, the dark edge cut, the spread split at its gap.
            # Then made as the reader shows it (`kpw6 render`), for a person to look at.
            gen = os.path.join(ROOT, "testdata", "generated")
            buf = io.BytesIO()
            with tarfile.open(fileobj=buf, mode="w") as t:
                for name in CROP_PAGES:
                    t.add(os.path.join(gen, name), f"crop-book/{name}")
            rc, _, e = ssh(f"rm -rf {DEV_DIR}/crop && mkdir -p {DEV_DIR}/crop && tar -C {DEV_DIR}/crop -xf -", data=buf.getvalue(), timeout=300)
            if rc != 0:
                raise Fail(f"crop book upload: {e.strip()}")
            book, state = f"{DEV_DIR}/crop/crop-book", f"{DEV_DIR}/crop/state.txt"
            runs = [out(f"{DEV_BIN} sim {book} --state {state} --from-start --script {'f' * 11} --pause-ms 0 --refresh-ms 1 2>&1", timeout=300)
                    for _ in range(2)]
            ok, info = crop_check(*runs)
            numbers["裁边"] = info
            if not ok:
                raise Fail(info)
            out(f"{DEV_BIN} render {book} --state {state} --out {DEV_DIR}/crop/shots 2>&1", timeout=300)
            for name in out(f"ls {DEV_DIR}/crop/shots").split():
                rc, png, _ = ssh(f"cat {DEV_DIR}/crop/shots/{name}")
                if rc == 0 and png.startswith(b"\x89PNG"):
                    with open(os.path.join(a.out, f"crop-{name}"), "wb") as f:
                        f.write(png)

        def quick_start():
            start()
            numbers["启动用时"] = f"{time.time() - took[0]:.1f} 秒（到主页出来）"

        def quick_read():
            # 系列 A's 第 1 卷: page turns timed; the lights and 反色 from the menu; 跳到… in its
            # contents (the folder's books).
            app.tap_act("Shelf", "list")
            app.tap_act("Open(0)", "list")
            at = app.mark()
            app.tap_act("Open(0)")
            _, pos = app.wait(r"^reading local 第 1 卷 \(6 files\)$", after=at)
            app.wait(r"^page 1/6 ", after=pos)
            for _ in range(4):
                at = app.mark()
                app.tap(150, 900)
                app.wait(r"^page \d+(\.\d)?/6 ", after=at)
            log = app.log()[pos:]
            totals = sorted(float(t) for t in re.findall(r"^page \d+(?:\.\d)?/6 .* total=([\d.]+)ms", log, re.M)[1:])
            if totals:
                numbers["翻页"] = f"中位 {totals[len(totals) // 2]:.0f} 毫秒，最长 {totals[-1]:.0f} 毫秒（{len(totals)} 页，含刷新）"
            ms = saves(log)
            if ms:
                numbers["翻页存进度"] = f"中位 {sorted(ms)[len(ms) // 2]:.1f} 毫秒，最长 {max(ms):.1f} 毫秒"
            app.open_menu()
            light_steps(6)
            # The folder's books are 第 1, 2, 10 卷: 5 is none of them, the nearest is 第 2 卷.
            app.open_menu()
            at = app.mark()
            app.tap_menu("Toc")
            app.wait(r"^menu toc 1/", after=at)
            at = app.mark()
            app.tap_toc("Jump")
            app.wait(r'^menu pad ""$', after=at)
            t = app.tap_pad("Digit('5')")
            app.wait(r'^menu pad "5"$', after=t)
            app.tap_pad("Go")
            app.wait(r"^menu toc jump 5 -> Nearest\(1\) .*第 2 卷", after=at)
            time.sleep(0.3)
            app.shot("toc-jump")
            at = app.mark()
            app.tap_toc("Close")
            app.wait(r"^menu page ", after=at)
            at = app.mark()
            app.tap(W // 2, 500)  # the page between the bars: the menu closes
            app.wait(r"^page \d+(\.\d)?/6 ", after=at)
            # 第 2 卷 from the list, then 回到 第 1 卷 where it was left (the menu's own button).
            app.open_menu()
            at = app.mark()
            app.tap_menu("Toc")
            app.wait(r"^menu toc 1/", after=at)
            at = app.mark()
            app.tap_toc("Pick(1)")
            app.wait(r"^reading local 第 2 卷 \(4 files\)$", after=at)
            app.open_menu()
            app.shot("menu-back-chapter")
            at = app.mark()
            app.tap_menu("BackChapter")
            text, end = app.wait(r"^menu back chapter 第 1 卷 page \d+$", after=at)
            left_at = int(text[text.rfind(" ", 0, end) + 1 : end])
            _, pos = app.wait(r"^reading local 第 1 卷 \(6 files\)$", after=at)
            app.wait(rf"^resuming at file {left_at}/6$", after=pos)
            at = app.mark()
            app.tap(W // 2, 40)  # top middle = back to the shelf
            app.wait(r"^screen list$", after=at)

        def quick_end():
            # 第 10 卷, the folder's last: its end note, then back to the shelf; on the home screen
            # 继续阅读 says the folder is done, and how long was read today.
            at = app.mark()
            app.tap_act("Open(2)")
            _, pos = app.wait(r"^reading local 第 10 卷 \(3 files\)$", after=at)
            app.wait(r"^page 1/3 ", after=pos)
            for want in ("2", "3"):
                t = app.mark()
                app.tap(150, 900)
                app.wait(rf"^page {want}(\.\d)?/3 ", after=t)
            t = app.mark()
            app.tap(150, 900)
            app.wait(r"^end note$", after=t)
            time.sleep(0.5)
            app.shot("last-page-note")
            t = app.mark()
            app.tap(150, 900)
            app.wait(r"^screen list$", after=t)
            app.tap_act("Back", "list")
            at = app.mark()
            app.tap_act("Back", "home")
            app.wait(r"^home 读完了 · 本地 · 点开回到文件夹$", after=at)
            text, end = app.wait(r"^home time 今天读了 .+$", after=at)
            numbers["阅读时长"] = text[text.rfind("\n", 0, end) + 1 : end].removeprefix("home time ")
            app.shot("home-folder-done")
            at = app.mark()
            app.tap_act("Continue", "list")
            app.wait(r"^folder done$", after=at)
            app.tap_act("Back", "home")

        def timed_quit():
            t0 = time.time()
            just_quit()
            numbers["退出用时"] = f"{time.time() - t0:.1f} 秒（到 Kindle 的界面回来之前）"

        def just_quit():
            app.tap_act("Quit")
            end = time.time() + 20
            while "lock" in out("ls /var/tmp/kpw6/ 2>/dev/null || true").split():
                if time.time() > end:
                    raise Fail("kpw6-run.sh did not finish after Quit")
                time.sleep(0.5)

        if a.only == "quick":
            by = {"start": quick_start, "quick reading": quick_read, "quick end": quick_end, "delete a book": shelf_delete,
                  "quit": timed_quit, "kindle ui back": kindle_ui_back}
            steps = [(n, by[n]) for n in QUICK]
        elif a.only == "start":
            steps = [("start", start), ("quit", just_quit)]
        elif a.only == "queue":
            steps = [("start", start), ("queue moves on while reading", queue_while_reading), ("quit", just_quit)]
        elif a.only == "resume":
            steps = [("start", start), ("downloads go on after a restart", downloads_resume), ("quit", just_quit)]
        elif a.only == "idle":
            steps = [("start", start), ("idle waits for a download", idle_download)]
        else:
            steps = [("start", start), ("ranking + swipe", ranking), ("comic", comic_page), ("fav, author, tag, download", comic_extras), ("read + back", read),
                         ("next chapter", next_chapter), ("continue", resume), ("categories", categories), ("local shelf", local_shelf),
                         ("shelf search + finished + journal", shelf_more), ("long reading", long_reading), ("settings", settings), ("delete a book", shelf_delete),
                         ("downloads", downloads), ("wifi off and on", wifi_off_and_on), ("search", search), ("login screen", login), ("quit", quit_),
                         ("crop pages", crop_pages), ("kindle ui back", kindle_ui_back)]

        for name, fn in steps:
            step(name, fn)
    except Fail as e:
        if not results or results[-1][1]:
            # Before any step (or between them): why it could not go on.
            numbers["没法接着跑"] = str(e).splitlines()[0]
    finally:
        # Never leave the screen taken over.
        if took and "lock" in out("ls /var/tmp/kpw6/ 2>/dev/null || true").split():
            ssh("sh /var/tmp/kpw6/rescue.sh")
        if "light0" in locals() and light0.isdigit():
            ssh(f"lipc-set-prop -i com.lab126.powerd flIntensity {light0}")
        # The warm light as it was, only if a step left it otherwise (the Kindle's own schedule
        # is not touched).
        if "warm0" in locals() and warm0.isdigit():
            if out("lipc-get-prop com.lab126.powerd currentAmberLevel 2>/dev/null; true").strip() != warm0:
                ssh(f"lipc-set-prop -i com.lab126.powerd currentAmberLevel {warm0}")
        if "wifi0" in locals() and wifi0 in ("0", "1"):
            ssh(f"lipc-set-prop com.lab126.cmd wirelessEnable {wifi0}")
        server.terminate()
        server.wait(timeout=10)
        server.stdout.close()
        log = App(a.out).log()
        with open(os.path.join(a.out, "ui.log"), "w", encoding="utf-8") as f:
            f.write(log)
        ssh(f"rm -f {FIFO}")
        if not a.keep:
            ssh(f"rm -rf {DEV_DIR} {DEV_BIN} {DEV_BIN}.tmp")
    for name, ok, info in results:
        print(f"{'PASS' if ok else 'FAIL'}  {name:18} {info}")
    with open(os.path.join(a.out, "ui.log"), encoding="utf-8") as f:
        peak = max([int(m) for m in re.findall(r"rss=(\d+)KB", f.read())] or [0])
    if peak:
        numbers["阅读时最高内存"] = f"{peak // 1024} MB"
    took = int(time.time() - started)
    numbers["这次用时"] = f"{took // 60} 分 {took % 60} 秒（预计约 {expected} 分钟）"
    print(summary(results, steps, numbers, manual_done, a.out, quick=a.only == "quick"), flush=True)
    passed = [name for name, ok, _ in results if ok]
    whole = steps and "没法接着跑" not in numbers and all(name in passed for name, _ in steps)
    sys.exit(0 if whole and all(ok for _, ok, _ in results) else 1)


if __name__ == "__main__":
    main()
