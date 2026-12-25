#!/bin/sh
# `kpw6 pica` (the command line) against tools/fake_pica.py on this computer: the fake server
# that the on-device test (tools/e2e.py) uses must keep agreeing with the client on signatures,
# login, listings, details and chapter downloads.
#
#   sh tools/test-pica-cli.sh [path/to/kpw6]     (default target/debug/kpw6; run
#                                                  tools/gen_testpages.py first for the pages)
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=${1:-$ROOT/target/debug/kpw6}
GEN=$ROOT/testdata/generated
[ -x "$BIN" ] || { echo "no $BIN: cargo build first" >&2; exit 2; }
[ -f "$GEN/page_tall.jpg" ] || { echo "no $GEN: run python3 tools/gen_testpages.py first" >&2; exit 2; }
T=$(mktemp -d)
# The server's port: any free one the first time (it says which), the same one after a restart,
# since the pages it served name it.
PORT=0
FAILS=0
SERVER=
trap 'kill "$SERVER" 2>/dev/null; rm -rf "$T"' EXIT
start_server() {   # $1 = image bytes per second
    python3 -I "$ROOT/tools/fake_pica.py" --port "$PORT" --rate "$1" >"$T/server.log" 2>&1 &
    SERVER=$!
    i=0; until grep -q "fake PicACG on" "$T/server.log"; do
        i=$((i + 1))
        if [ $i -gt 100 ] || ! kill -0 "$SERVER" 2>/dev/null; then
            echo "fake server did not start:"; cat "$T/server.log"; exit 1
        fi
        sleep 0.1
    done
    PORT=$(sed -n 's|^fake PicACG on http://127\.0\.0\.1:\([0-9]*\)/$|\1|p' "$T/server.log")
    [ -n "$PORT" ] || { echo "fake server said no port:"; cat "$T/server.log"; exit 1; }
    export KPW6_PICA_API="http://127.0.0.1:$PORT/"
}
start_server 100000000
export KPW6_PICA_DIR="$T/data"
mkdir "$T/data"

fail() { echo "FAIL [$*]"; sed 's/^/    /' "$T/out"; FAILS=$((FAILS + 1)); }
pica() { "$BIN" pica "$@" >"$T/out" 2>&1; }       # $? = kpw6's exit status, output in $T/out
has() { grep -q -F -- "$1" "$T/out"; }

if echo wrong | pica login reader@example.com || ! has "1004" || [ -e "$T/data/token" ]; then fail "wrong password is refused"; fi
if ! echo test | pica login reader@example.com || [ "$(cat "$T/data/token" 2>/dev/null)" != TOKEN ] || ! has "测试用户"; then fail "login"; fi
{ pica me && has "Lv.3"; } || fail "me"
{ pica punch && has "ok"; } || fail "punch"
{ pica rank && [ "$(grep -c ' c0000000000000000000000' "$T/out")" = 9 ]; } || fail "rank lists 9"
{ pica fav && has "共 25 本" && [ "$(grep -c ' c0000000000000000000000' "$T/out")" = 20 ]; } || fail "fav page 1"
{ pica fav --page 2 && [ "$(grep -c ' c0000000000000000000000' "$T/out")" = 5 ]; } || fail "fav page 2"
{ pica cats && has "WEBTOON"; } || fail "cats"
# A reader that stops early (`kpw6 pica fav | head`): `true` exits before the reply comes, so
# kpw6 writes into a closed pipe; it must end quietly with 141, as cat or seq would.
{ "$BIN" pica fav 2>"$T/out"; echo $? >"$T/rc"; } | true
{ [ "$(cat "$T/rc")" = 141 ] && ! has "panicked"; } || fail "closed stdout pipe ends quietly (status $(cat "$T/rc"))"
{ pica info c00000000000000000000001 && has "45话" && has "第45話"; } || fail "info: 45 chapters over two pages"
{ pica comments c00000000000000000000001 && has "共 2 条"; } || fail "comments"
{ pica knights && has "上传者0"; } || fail "knights"

# A chapter download: every page arrives whole, and each is one of the generated images.
{ pica rank && pica get 1 1 && has "12/12 页"; } || fail "get 1 1"
ep=$T/data/cache/c00000000000000000000001/1
{ [ "$(find "$ep" -name '0*' | wc -l)" = 12 ] && [ -f "$ep/pages.tsv" ]; } || fail "12 pages and pages.tsv in the cache"
for f in "$ep"/0*; do
    sum=$(cksum <"$f")
    found=""; for g in "$GEN"/*; do [ "$(cksum <"$g")" = "$sum" ] && found=1 && break; done
    [ -n "$found" ] || fail "page $(basename "$f") is not a served image"
done
{ pica cache && has "完整 1/"; } || fail "cache lists the chapter as complete"

# Reading a cached chapter while nothing can be saved (a full Kindle): last-ep.txt and the
# reading position fail to save (each is a directory here), and the chapter still reads through.
mkdir "$T/data/last-ep.txt" "$T/data/sim-progress.txt"
{ pica sim 1 1 --script ffff --pause-ms 0 --refresh-ms 1 && has "sim: 4 turns" && has "not saved"; } || fail "a chapter reads when nothing can be saved"
rmdir "$T/data/last-ep.txt" "$T/data/sim-progress.txt"

# The disk filling up mid-chapter: writes over 200 KB fail (EFBIG, through the same write path
# as ENOSPC). The pages that fit are whole, nothing half-written or temporary is left, and the
# next run fetches the rest.
ep2=$T/data/cache/c00000000000000000000001/2
if sh -c 'trap "" XFSZ; ulimit -f 400; exec "$@"' sh "$BIN" pica get 1 2 >"$T/out" 2>&1; then fail "get with a full disk reports failure"; fi
{ has "页失败" && ! has "panicked"; } || fail "get with a full disk says pages failed"
[ -z "$(find "$T/data" -name '*.tmp')" ] || fail "temporary files left after a full disk: $(find "$T/data" -name '*.tmp')"
for f in "$ep2"/0*; do
    [ -e "$f" ] || continue
    sum=$(cksum <"$f")
    found=""; for g in "$GEN"/*; do [ "$(cksum <"$g")" = "$sum" ] && found=1 && break; done
    [ -n "$found" ] || fail "page $(basename "$f") was left half-written by a full disk"
done
{ [ "$(find "$ep2" -name '0*' | wc -l)" -lt 12 ] && [ -f "$ep2/pages.tsv" ]; } || fail "a full disk stops some pages, keeps pages.tsv"
{ pica get 1 2 && has "12/12 页"; } || fail "get after a full disk completes the chapter"

# The server going away mid-chapter (Wi-Fi gone, connection reset): pages arrive slowly and the
# server is killed while some are half sent. Nothing broken or temporary is left, and once it
# is back the same command completes the chapter.
kill "$SERVER"; wait "$SERVER" 2>/dev/null
start_server 300000
ep4=$T/data/cache/c00000000000000000000001/4
"$BIN" pica get 1 4 >"$T/out" 2>&1 &
GET=$!
sleep 2
kill "$SERVER"; wait "$SERVER" 2>/dev/null
if wait "$GET"; then fail "get with the server gone reports failure"; fi
{ has "页失败" && ! has "panicked"; } || fail "get with the server gone says pages failed"
[ -z "$(find "$T/data" -name '*.tmp')" ] || fail "temporary files left after the server went away"
for f in "$ep4"/0*; do
    [ -e "$f" ] || continue
    sum=$(cksum <"$f")
    found=""; for g in "$GEN"/*; do [ "$(cksum <"$g")" = "$sum" ] && found=1 && break; done
    [ -n "$found" ] || fail "page $(basename "$f") was left broken when the server went away"
done
[ "$(find "$ep4" -name '0*' | wc -l)" -lt 12 ] || fail "the server went away before the chapter was done"
start_server 100000000
{ pica get 1 4 && has "12/12 页"; } || fail "get after the server is back completes the chapter"

# The fake server, like the real one, answers a badly signed request with an empty success.
{ pica api "comics/c00000000000000000000001" && has "测试漫画 1 号"; } || fail "api with a good signature"

{ pica logout && [ ! -e "$T/data/token" ]; } || fail "logout"
if pica rank; then fail "rank needs a login after logout"; fi

if [ $FAILS = 0 ]; then echo "kpw6 pica against fake_pica.py: all checks passed"; else echo "$FAILS failure(s)"; exit 1; fi
