#!/usr/bin/env python3
"""A fake PicACG server for testing kpw6 on the Kindle without anyone's account or content.

Checks request signatures like the real server (a bad one gets an empty "success"), wants the
token "TOKEN", and serves made-up comics whose pages and covers are the generated test pages
(testdata/generated, from tools/gen_testpages.py). Image bytes are sent at --rate bytes/s.

    python3 -I tools/fake_pica.py --host 192.168.15.201 --port 8765 [--rate 4000000]

Comic ids are 24 hex digits: c0...01 .. c0...0c. Comic 1 has 45 chapters (two eps pages of 40),
the others 1-3 chapters of 12 pages. 25 favourites (two pages of 20), 9 on each leaderboard.
"""
import argparse
import base64
import hashlib
import hmac
import json
import os
import re
import sys
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class Server(ThreadingHTTPServer):
    def handle_error(self, request, client_address):
        # The app hanging up mid-response (a stopped download, a cover no longer wanted) is
        # normal: no traceback for it.
        if not isinstance(sys.exc_info()[1], (ConnectionResetError, BrokenPipeError)):
            super().handle_error(request, client_address)

API_KEY = "C69BAF41DA5ABD1FFEDC6D2FEA56B"
SECRET = '~d}$Q7$eIni=V)9\\RK/P.RM4;9[7|@/CA}b~OW!3?EV`:<>M7pddUBL5n|0/*Cn'
IMAGES = ["page_tall.jpg", "page_big.jpg", "spread.jpg", "page_tall.webp", "dark.jpg", "page_tall_lossless.webp"]
TAGS = ["标签甲", "標籤乙", "Tag C", "很长很长很长的标签名字", "丁", "戊己庚"]
FAVS = set()
LIKED = set()
CATEGORIES = ["全彩", "長篇", "短篇", "純愛", "生肉", "同人", "百合花園", "單行本", "WEBTOON", "東方", "Cosplay", "歐美"]


def cid(n):
    return "c0" + format(n, "022x")


def comic(n, base):
    eps = 45 if n == 1 else 1 + n % 3
    cover = f"{base}/static/cover/{IMAGES[n % len(IMAGES)]}"
    b64 = base64.urlsafe_b64encode(cover.encode()).decode().rstrip("=")
    return {
        "_id": cid(n),
        "title": f"测试漫画 {n} 号：一个用来测试换行的很长很长的标题 Test Comic {n}",
        "author": f"作者{n}",
        "pagesCount": eps * 12,
        "epsCount": eps,
        "finished": n % 2 == 0,
        "categories": [CATEGORIES[n % len(CATEGORIES)], "長篇"],
        "tags": TAGS[n % 3 :],
        "thumb": {"fileServer": base, "path": f"tobeimg/sig/rs:fill:300:400:0/g:sm/{b64}.jpg", "originalName": "cover.jpg"},
        "likesCount": 100 * n,
        "totalLikes": 100 * n,
        "totalComments": comments_total(n),
        "updated_at": f"2026-12-{n:02d}T09:00:00.000Z" if n % 4 else f"2025-0{n // 4}-15T09:00:00.000Z",
        "description": f"这是第 {n} 号测试漫画的简介。页面是程序生成的测试图，用来在 Kindle 上测试阅读器。" * 2,
    }


def creator(n):
    """Who uploaded comic n: three uploaders, comics 3, 6, 9, 12 by the first (only in details,
    as on the real server)."""
    return {"_id": "ab" + format(n % 3, "022x"), "name": f"上传者{n % 3}", "level": 5}


def comments_total(n):
    # Comic 7: two pages of comments (and one pinned); the others a few, comic 2 none.
    return {7: 27, 2: 0}.get(n, n % 4 + 1)


def comment(n, k):
    """Comment k (1 = oldest) on comic n: short and long ones, one in two paragraphs."""
    text = [
        f"第 {k} 条评论。",
        f"第 {k} 条评论：这一话的分镜很好看，" + "字很多，用来测试换行。" * 6,
        f"第 {k} 条评论，两段。\n第二段在这里。",
    ][k % 3]
    return {
        "_id": "e0" + f"{n:02d}{k:04d}".rjust(22, "0"),
        "content": text,
        "_user": {"name": f"读者{k}", "level": k % 9 + 1},
        "created_at": f"2026-11-{k % 28 + 1:02d}T08:30:00.000Z",
        "likesCount": k * 3 % 17,
        "commentsCount": k % 4,
        "isTop": False,
        "hide": k == 5,
    }


def sort_docs(docs, s):
    """dd: as listed (comic 1 first), da: reversed, ld: most likes first, vd: odd numbers first."""
    if s == "da":
        return docs[::-1]
    if s == "ld":
        return sorted(docs, key=lambda c: -c["likesCount"])
    if s == "vd":
        return sorted(docs, key=lambda c: (int(c["_id"], 16) % 2 == 0, c["_id"]))
    return docs


def paged(docs, page, limit):
    pages = max(1, (len(docs) + limit - 1) // limit)
    return {"docs": docs[(page - 1) * limit : page * limit], "total": len(docs), "limit": limit, "page": page, "pages": pages}


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    img_dir = ""
    base = ""
    rate = 4_000_000
    stats = {"api": 0, "img": 0, "bytes": 0, "badsig": 0}
    # GET /__down?on=1 makes every other request fail (503) until /__down?on=0: the app offline.
    down = False
    # GET /__auth?ok=0 refuses the token (401) until /__auth?ok=1: the login has expired.
    auth_ok = True
    # GET /__hold?path=P&ms=N: an image whose path ends in P waits N ms first (ms=0: none). A
    # page that is still downloading when it is turned to, on purpose.
    hold = ("", 0)

    def log_message(self, *a):
        pass

    def send(self, code, body, ctype="application/json; charset=utf-8", slow=False):
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        step = 65536
        for i in range(0, len(body), step):
            self.wfile.write(body[i : i + step])
            if slow:
                time.sleep(len(body[i : i + step]) / self.rate)

    def ok(self, data):
        self.send(200, json.dumps({"code": 200, "message": "success", "data": data}, ensure_ascii=False).encode())

    def signed(self, method):
        p = self.path.lstrip("/")
        h = self.headers
        msg = (p + h.get("time", "") + h.get("nonce", "") + method + API_KEY).lower()
        sig = hmac.new(SECRET.encode(), msg.encode(), hashlib.sha256).hexdigest()
        fresh = abs(int(h.get("time", "0") or 0) - time.time()) < 600
        if sig != h.get("signature") or not fresh:
            Handler.stats["badsig"] += 1
            self.send(200, b'{"code":200,"message":"success"}')
            return False
        Handler.stats["quality"] = h.get("image-quality", "")
        if (h.get("authorization") != "TOKEN" or not Handler.auth_ok) and not p.startswith("auth/"):
            self.send(401, b'{"code":401,"error":"1005","message":"unauthorized"}')
            return False
        return True

    def do_POST(self):
        n = int(self.headers.get("Content-Length", "0") or 0)
        body = json.loads(self.rfile.read(n) or b"{}")
        if Handler.down:
            return self.send(503, b"down", "text/plain")
        if not self.signed("POST"):
            return
        Handler.stats["api"] += 1
        p = urllib.parse.urlparse(self.path.lstrip("/"))
        if p.path == "auth/sign-in":
            if body.get("password") == "test":
                return self.ok({"token": "TOKEN"})
            return self.send(400, b'{"code":400,"error":"1004","message":"invalid email or password"}')
        if p.path == "users/punch-in":
            return self.ok({"res": {"status": "ok"}})
        if p.path == "comics/advanced-search":
            page = int(urllib.parse.parse_qs(p.query).get("page", ["1"])[0])
            kw = body.get("keyword", "")
            docs = [c for c in (comic(i, self.base) for i in range(1, 13)) if kw.lower() in (c["title"] + " " + c["author"]).lower()]
            return self.ok({"comics": paged(sort_docs(docs, body.get("sort", "dd")), page, 20)})
        if p.path.startswith("comics/") and p.path.endswith("/favourite"):
            i = p.path.split("/")[1]
            if i in FAVS:
                FAVS.discard(i)
                return self.ok({"action": "un_favourite"})
            FAVS.add(i)
            return self.ok({"action": "favourite"})
        if p.path.startswith("comics/") and p.path.endswith("/like"):
            i = p.path.split("/")[1]
            if i in LIKED:
                LIKED.discard(i)
                return self.ok({"action": "unlike"})
            LIKED.add(i)
            return self.ok({"action": "like"})
        self.send(404, b'{"code":404,"message":"not found"}')

    def do_GET(self):
        p = urllib.parse.urlparse(self.path.lstrip("/"))
        q = urllib.parse.parse_qs(p.query)
        if p.path == "__down":
            Handler.down = q.get("on", ["1"])[0] == "1"
            return self.send(200, b"ok", "text/plain")
        if p.path == "__auth":
            Handler.auth_ok = q.get("ok", ["1"])[0] == "1"
            return self.send(200, b"ok", "text/plain")
        if p.path == "__rate":
            # GET /__rate?bps=N: image bytes per second from now on.
            Handler.rate = max(1000, int(q.get("bps", ["4000000"])[0]))
            return self.send(200, str(Handler.rate).encode(), "text/plain")
        if p.path == "__hold":
            Handler.hold = (q.get("path", [""])[0], int(q.get("ms", ["0"])[0]))
            return self.send(200, b"ok", "text/plain")
        if Handler.down:
            return self.send(503, b"down", "text/plain")
        if p.path.startswith("static/"):
            if Handler.hold[0] and Handler.hold[1] > 0 and p.path.endswith(Handler.hold[0]):
                time.sleep(Handler.hold[1] / 1000)
            name = p.path.rsplit("/", 1)[-1]
            if name not in IMAGES:
                return self.send(404, b"no such image", "text/plain")
            data = open(os.path.join(self.img_dir, name), "rb").read()
            Handler.stats["img"] += 1
            Handler.stats["bytes"] += len(data)
            return self.send(200, data, "image/jpeg", slow=True)
        if p.path == "stats":
            return self.send(200, json.dumps(Handler.stats).encode())
        if not self.signed("GET"):
            return
        Handler.stats["api"] += 1
        page = int(q.get("page", ["1"])[0])
        parts = p.path.split("/")
        if p.path == "init":
            return self.ok({"status": "ok"})
        if p.path == "users/profile":
            return self.ok({"user": {"name": "测试用户", "level": 3, "exp": 120, "title": "萌新", "isPunched": False}})
        if p.path == "keywords":
            return self.ok({"keywords": ["测试漫画", "Test", "没有这本"]})
        if p.path == "categories":
            cats = [{"title": "援助", "isWeb": True, "link": "https://example.invalid"}] + [{"title": c, "isWeb": False} for c in CATEGORIES]
            return self.ok({"categories": cats})
        if p.path == "users/favourite":
            return self.ok({"comics": paged([comic(i % 12 + 1, self.base) for i in range(25)], page, 20)})
        if p.path == "comics/random":
            # A different batch each time: the 12 comics, rotated by how often it was asked.
            Handler.stats["random"] = Handler.stats.get("random", 0) + 1
            off = Handler.stats["random"] * 5
            return self.ok({"comics": [comic((i + off) % 12 + 1, self.base) for i in range(12)]})
        if p.path == "comics/knight-leaderboard":
            # The three uploaders (4 comics each), their avatars a comic's cover.
            users = [dict(creator(k), comicsUploaded=4, avatar=comic(k + 3, self.base)["thumb"]) for k in range(3)]
            return self.ok({"users": users})
        if p.path == "comics/leaderboard":
            off = {"H24": 0, "D7": 3, "D30": 6}.get(q.get("tt", ["H24"])[0], 0)
            return self.ok({"comics": [comic((i + off) % 12 + 1, self.base) for i in range(9)]})
        if p.path == "comics" and "ca" in q:
            docs = [comic(i, self.base) for i in range(1, 13) if creator(i)["_id"] == q["ca"][0]]
            return self.ok({"comics": paged(sort_docs(docs, q.get("s", ["dd"])[0]), page, 20)})
        if p.path == "comics" and not ("c" in q or "t" in q or "a" in q):
            docs = [comic(i, self.base) for i in range(12, 0, -1)]
            return self.ok({"comics": paged(sort_docs(docs, q.get("s", ["dd"])[0]), page, 20)})
        if p.path == "comics" and ("c" in q or "t" in q or "a" in q):
            key, field = next((k, f) for k, f in (("c", "categories"), ("t", "tags"), ("a", "author")) if k in q)
            v = q[key][0]
            docs = [comic(i, self.base) for i in range(1, 13) if (v == comic(i, self.base)[field] if field == "author" else v in comic(i, self.base)[field])]
            return self.ok({"comics": paged(sort_docs(docs, q.get("s", ["dd"])[0]), page, 20)})
        if len(parts) == 3 and parts[0] == "comments" and parts[2] == "childrens" and re.fullmatch(r"e0\d{22}", parts[1]):
            # Comment k on comic n has k % 4 replies, oldest first.
            n, k = int(parts[1][-6:-4]), int(parts[1][-4:])
            docs = [{"_id": "f0" + f"{n:02d}{k:04d}{j}".rjust(22, "0"), "content": f"回复 {j}：同意第 {k} 条。", "_user": {"name": f"回复者{j}", "level": j}, "created_at": f"2026-12-0{j}T09:00:00.000Z", "likesCount": j, "commentsCount": 0} for j in range(1, k % 4 + 1)]
            return self.ok({"comments": paged(docs, page, 20)})
        if len(parts) >= 2 and parts[0] == "comics" and parts[1].startswith("c0"):
            n = int(parts[1], 16) & 0xFFFF
            if not 1 <= n <= 12:
                return self.send(400, b'{"code":400,"error":"1014","message":"comic not found"}')
            c = comic(n, self.base)
            if len(parts) == 2:
                return self.ok({"comic": dict(c, isFavourite=c["_id"] in FAVS, isLiked=c["_id"] in LIKED, _creator=creator(n))})
            if parts[2:] == ["comments"]:
                # Newest first, 20 a page (page as a string, as the real server sends it); the
                # pinned one comes separately (and in the list too).
                docs = [comment(n, k) for k in range(comments_total(n), 0, -1)]
                listing = paged(docs, page, 20)
                listing["page"] = str(listing["page"])
                top = [dict(comment(n, 1), isTop=True, content="置顶：请友善评论。")] if docs and page == 1 else []
                return self.ok({"comments": listing, "topComments": top})
            if parts[2:] == ["eps"]:
                total = c["epsCount"]
                # Newest first, as the real server lists them.
                docs = [{"_id": f"ep{o}", "title": f"第{o}話", "order": o} for o in range(total, 0, -1)]
                return self.ok({"eps": paged(docs, page, 40)})
            if len(parts) == 5 and parts[2] == "order" and parts[4] == "pages":
                order = int(parts[3])
                if not 1 <= order <= c["epsCount"]:
                    return self.send(400, b'{"code":400,"message":"no such chapter"}')
                docs = [{"media": {"originalName": f"{k:03d}_{IMAGES[k % len(IMAGES)]}", "path": f"tobs/x/{IMAGES[k % len(IMAGES)]}", "fileServer": self.base}} for k in range(12)]
                return self.ok({"pages": paged(docs, page, 5), "ep": {"title": f"第{order}話"}})
        self.send(404, b'{"code":404,"message":"not found"}')


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--host", default="127.0.0.1")
    ap.add_argument("--port", type=int, default=8765, help="0: any free port (printed)")
    ap.add_argument("--rate", type=int, default=4_000_000)
    ap.add_argument("--images", default=os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "testdata", "generated"))
    a = ap.parse_args()
    missing = [i for i in IMAGES if not os.path.exists(os.path.join(a.images, i))]
    if missing:
        sys.exit(f"missing {missing} in {a.images}: run tools/gen_testpages.py first")
    # Bound before the line that says it is up (tools/test-pica-cli.sh waits for it), and with
    # the port it got: --port 0 takes any free one.
    srv = Server((a.host, a.port), Handler)
    Handler.img_dir, Handler.base, Handler.rate = a.images, f"http://{a.host}:{srv.server_address[1]}", a.rate
    print(f"fake PicACG on {Handler.base}/", flush=True)
    srv.serve_forever()


if __name__ == "__main__":
    main()
