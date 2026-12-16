#!/bin/sh
# Runs dist/deploy.sh on a Linux host with ssh stubbed to run the remote command here, in a copy
# of the repo, and checks that files land whole, that a failed copy stops the deploy and keeps the
# old file, and that a script running from the Kindle's folder is not rewritten under it.
#
#   sh tools/test-deploy.sh [SHELL]    SHELL runs the remote commands: dash (default sh), or
#                                      "busybox sh" for the Kindle's own shell
set -u
SHELL_CMD=${1:-sh}
ROOT=$(cd "$(dirname "$0")/.." && pwd)
T=$(mktemp -d)
FAILS=0
trap 'rm -rf "$T"' EXIT
fail() { echo "FAIL: $CASE: $*"; FAILS=$((FAILS + 1)); }

# A repo with deploy.sh, two scripts, a binary and a page; the "Kindle" is $T/kindle.
R=$T/repo
mkdir -p "$R/dist" "$R/target/armv7-unknown-linux-musleabihf/release" "$R/testdata/generated" "$T/bin"
cp "$ROOT/dist/deploy.sh" "$R/dist/"
printf '#!/bin/sh\necho one\n' >"$R/dist/a.sh"
printf '#!/bin/sh\necho two\n' >"$R/dist/b.sh"
head -c 300000 /dev/urandom >"$R/target/armv7-unknown-linux-musleabihf/release/kpw6"
printf 'page' >"$R/testdata/generated/p1.png"
# ssh HOST CMD: CMD runs here, in the shell under test; $T/remote-bin (if any) comes first on PATH.
# shellcheck disable=SC2016  # $PATH and $* belong to the stub, not to this script
printf '#!/bin/sh\nshift\nPATH="%s/remote-bin:$PATH" exec %s -c "$*"\n' "$T" "$SHELL_CMD" >"$T/bin/ssh"
chmod 755 "$T/bin/ssh"
deploy() { PATH="$T/bin:$PATH" KINDLE_DEST="$T/kindle" sh "$R/dist/deploy.sh" >"$T/out" 2>&1; }
K=$T/kindle

CASE="first deploy"
deploy || fail "exit $?: $(cat "$T/out")"
for f in a.sh b.sh; do cmp -s "$R/dist/$f" "$K/$f" || fail "$f differs"; done
cmp -s "$R/target/armv7-unknown-linux-musleabihf/release/kpw6" "$K/kpw6" || fail "kpw6 differs"
cmp -s "$R/testdata/generated/p1.png" "$K/pages/p1.png" || fail "page differs"
[ -x "$K/kpw6" ] || fail "kpw6 not executable"
[ ! -e "$K/deploy.sh" ] || fail "deploy.sh copied"
[ -z "$(find "$K" -name '*.part')" ] || fail "left: $(find "$K" -name '*.part')"

CASE="a copy that fails half way"
cp "$K/kpw6" "$T/old-kpw6"
head -c 300000 /dev/urandom >"$R/target/armv7-unknown-linux-musleabihf/release/kpw6"
printf '#!/bin/sh\necho three\n' >"$R/dist/a.sh"
# The remote cat writes 1000 bytes and fails (a full disk, a dropped connection).
mkdir "$T/remote-bin"
printf '#!/bin/sh\nhead -c 1000\nexit 1\n' >"$T/remote-bin/cat"
chmod 755 "$T/remote-bin/cat"
deploy && fail "exit 0: $(cat "$T/out")"
grep -q "copying .*kpw6 .*failed" "$T/out" || fail "no error said: $(cat "$T/out")"
cmp -s "$T/old-kpw6" "$K/kpw6" || fail "old kpw6 not kept whole ($(wc -c <"$K/kpw6") bytes)"
grep -q "echo one" "$K/a.sh" || fail "went on after the failure: a.sh is $(cat "$K/a.sh")"
[ -z "$(find "$K" -name '*.part')" ] || fail "left: $(find "$K" -name '*.part')"
rm -r "$T/remote-bin"

CASE="a script that is running while it is deployed"
# A long first line pushed in front of the old ones: rewritten in place, the running shell would
# read from its old offset into the middle of this file.
printf '#!/bin/sh\nsleep 1\necho "%s" >"%s/ran"\n' restored "$T" >"$K/a.sh"
printf '#!/bin/sh\n# %s\nsleep 1\necho "%s" >"%s/ran"\n' \
    "a newer version, with a longer comment line in front of the same lines as the old one" \
    restored "$T" >"$R/dist/a.sh"
$SHELL_CMD "$K/a.sh" 2>"$T/run-err" &
RUN=$!
sleep 0.3
deploy || fail "exit $?: $(cat "$T/out")"
wait "$RUN"
[ "$(cat "$T/ran" 2>/dev/null)" = restored ] || fail "running script broke: $(cat "$T/run-err")"
[ ! -s "$T/run-err" ] || fail "running script said: $(cat "$T/run-err")"
cmp -s "$R/dist/a.sh" "$K/a.sh" || fail "new a.sh not in place"

if [ $FAILS = 0 ]; then echo "deploy.sh under $SHELL_CMD: all cases passed"; else echo "$FAILS failure(s)"; exit 1; fi
