#!/bin/sh
# Runs dist/kpw6-run.sh on a Linux host with the Kindle's commands stubbed out, and checks that
# every way the app can end (normal exit, crash, signal to the wrapper, SIGKILL of the wrapper)
# gives the screen, the window manager, volumd, pillow, the passcode and the stopped jobs back,
# and leaves no process or state behind.
#
#   sh tools/test-kpw6-run.sh [SHELL]    SHELL runs the script and its re-exec: dash (default sh),
#                                        or "busybox sh" for the Kindle's own shell
# shellcheck disable=SC2016  # wait_for's conditions are eval'ed later, on purpose
set -u
SHELL_CMD=${1:-sh}
# The stub "sh" below must not find itself on PATH: make the shell's own name absolute.
SHELL_BIN=$(command -v "${SHELL_CMD%% *}") || { echo "no shell ${SHELL_CMD%% *}" >&2; exit 2; }
case $SHELL_CMD in *" "*) SHELL_ARGS=" ${SHELL_CMD#* }" ;; *) SHELL_ARGS="" ;; esac
ROOT=$(cd "$(dirname "$0")/.." && pwd)
RUN="$ROOT/dist/kpw6-run.sh"
T=$(mktemp -d)
FAILS=0
cleanup() { pkill -KILL -f "$T/" 2>/dev/null; rm -rf "$T"; }
trap cleanup EXIT

# ---------------------------------------------------------------- stubs
mkdir "$T/bin"
stub() { printf '#!/bin/sh\necho "%s $*" >>"%s/calls"\n%s\n' "$1" "$T" "${2:-}" >"$T/bin/$1"; chmod 755 "$T/bin/$1"; }
# kpw6-run.sh re-execs itself and runs rescue.sh with plain "sh": make that the shell under test.
printf '#!/bin/sh\nexec %s%s "$@"\n' "$SHELL_BIN" "$SHELL_ARGS" >"$T/bin/sh"; chmod 755 "$T/bin/sh"
stub lipc-get-prop 'case "$*" in *"powerd state"*) echo active ;; *isCharging*) echo 0 ;; esac'
stub lipc-set-prop
stub lipc-wait-event 'exec sleep 1000'
stub killall
stub start
stub stop
stub usleep 'sleep 0.05'
stub status "if grep -qx \"\$1\" \"$T/running\" 2>/dev/null; then echo \"\$1 start/running\"; else echo \"\$1 stop/waiting\"; fi"
cat >"$T/app" <<APP
#!/bin/sh
echo "app \$APP_MODE" >>"$T/calls"
[ -e "\$KPW6_PASSCODE_FILE" ] && echo "app sees passcode" >>"$T/calls"
echo APPDRAW >"\$KPW6_FB"
case "\$APP_MODE" in
    ok) exit 0 ;;
    crash) exit 3 ;;
    segv) kill -SEGV \$\$ ;;
    hang) : >"$T/app.started"; exec sleep 1000 ;;
esac
APP
chmod 755 "$T/app"

fail() {
    echo "FAIL [$CASE]: $*"; FAILS=$((FAILS + 1))
    [ -n "$LOGGED" ] && return; LOGGED=1
    sed 's/^/    log: /' "$T/st/log" 2>/dev/null; sed 's/^/    call: /' "$T/calls"
}
line() { grep -n -x -F "$1" "$T/calls" | head -1 | cut -d: -f1; }
tagged() {
    for d in /proc/[0-9]*; do
        { tr '\000' '\n' <"$d/environ"; } 2>/dev/null | grep -qx 'KPW6_TAG=kpw6' && echo "${d#/proc/}"
    done
}

# Fresh state for a case: $ST, the framebuffer file and the passcode file.
setup() {
    CASE=$1 LOGGED=""
    rm -rf "$T/st" "$T/calls" "$T/app.started" "$T/running" "$T/out"
    : >"$T/calls"
    echo ORIG >"$T/fb"
    rm -f "$T/passcode"
}
# A background job of a non-interactive shell starts with SIGINT ignored, and a shell cannot trap
# a signal it was started with ignored: give the wrapper the default back, as from a terminal.
# Never run two of these tests at once: rescue.sh stops every kpw6-tagged process on the machine.
launch() { # [ENV=... ...] -- start the wrapper in the background, $W = its pid
    env --default-signal=INT,QUIT PATH="$T/bin:$PATH" KPW6_STATE="$T/st" KPW6_FB="$T/fb" KPW6_PASSCODE_FILE="$T/passcode" "$@" \
        "$T/bin/sh" "$RUN" "$T/app" >"$T/out" 2>&1 &
    W=$!
}
wait_for() { # FILE-or-test, seconds
    i=0; while [ $i -lt $(($2 * 10)) ]; do eval "$1" && return 0; sleep 0.1; i=$((i + 1)); done; return 1
}

# Everything taken over during the run is given back after it, and nothing is left behind.
check_restored() {
    a=$(line "app $1")
    [ -n "$a" ] || { fail "the app never ran: $(cat "$T/out")"; return; }
    for pair in "killall -STOP awesome|killall -CONT awesome" "killall -STOP volumd|killall -CONT volumd" \
        "lipc-set-prop com.lab126.pillow disableEnablePillow disable|lipc-set-prop com.lab126.pillow disableEnablePillow enable"; do
        before=$(line "${pair%%|*}"); after=$(grep -n -x -F "${pair#*|}" "$T/calls" | tail -1 | cut -d: -f1)
        if [ -z "$before" ] || [ "$before" -ge "$a" ]; then fail "not done before the app: ${pair%%|*}"; fi
        if [ -z "$after" ] || [ "$after" -le "$a" ]; then fail "not undone after the app: ${pair#*|}"; fi
    done
    [ -n "$(line 'lipc-set-prop com.lab126.appmgrd start app://com.lab126.booklet.home')" ] || fail "home screen not started"
    [ "$(cat "$T/fb")" = ORIG ] || fail "screen content not put back: $(cat "$T/fb")"
    wait_for '[ -z "$(tagged)" ]' 5 || fail "processes left behind: $(tagged)"
    [ ! -e "$T/st/lock" ] || fail "lock left behind"
    for f in app.pid handler.pid sentinel.pid lwe.pid keepawake.pid fifo jobs pillow awesome volumd fb.dump passcode; do
        [ ! -e "$T/st/$f" ] || fail "state file left behind: $f"
    done
}
expect_rc() { [ "$1" = "$2" ] || fail "exit status $1, expected $2: $(cat "$T/out")"; }

# ---------------------------------------------------------------- cases
for mode in ok:0 crash:3 segv:139; do
    setup "app ${mode%:*}"
    launch APP_MODE="${mode%:*}"; wait "$W"; expect_rc $? "${mode#*:}"
    check_restored "${mode%:*}"
done

for sig in TERM:143 INT:130 HUP:129; do
    setup "wrapper gets SIG${sig%:*}"
    launch APP_MODE=hang
    wait_for '[ -e "$T/app.started" ]' 10 || fail "app did not start"
    kill -"${sig%:*}" "$W"; wait "$W"; expect_rc $? "${sig#*:}"
    check_restored hang
done

setup "wrapper SIGKILLed: the sentinel restores"
launch APP_MODE=hang
wait_for '[ -e "$T/app.started" ]' 10 || fail "app did not start"
kill -KILL "$W"; wait "$W" 2>/dev/null
wait_for '[ ! -e "$T/st/lock" ]' 15 || fail "sentinel did not run rescue"
check_restored hang

setup "second instance is refused, first keeps running"
launch APP_MODE=hang; FIRST=$W
wait_for '[ -e "$T/app.started" ]' 10 || fail "app did not start"
launch APP_MODE=ok; wait "$W"; rc=$?
if [ $rc != 1 ] || ! grep -q "already running" "$T/out"; then fail "second instance: rc $rc, $(cat "$T/out")"; fi
[ -z "$(line 'app ok')" ] || fail "second instance ran its app"
kill -0 "$FIRST" 2>/dev/null || fail "first instance died"
kill -TERM "$FIRST"; wait "$FIRST"
check_restored hang

setup "stale lock from a dead process is rescued"
mkdir -p "$T/st/lock"; sh -c 'echo $$' >"$T/st/lock/pid"   # that sh has exited: a dead pid
launch APP_MODE=ok; wait "$W"; expect_rc $? 0
check_restored ok

setup "passcode set: refused without DISABLE_PASSCODE, nothing touched"
: >"$T/passcode"
launch APP_MODE=ok; wait "$W"; rc=$?
if [ $rc != 1 ] || ! grep -q "passcode is enabled" "$T/out"; then fail "rc $rc, $(cat "$T/out")"; fi
[ -z "$(line 'killall -STOP awesome')" ] || fail "took over anyway"
[ -e "$T/passcode" ] || fail "passcode file removed"
[ ! -e "$T/st/lock" ] || fail "lock left behind"
wait_for '[ -z "$(tagged)" ]' 5 || fail "processes left behind: $(tagged)"

setup "DISABLE_PASSCODE=1: removed while running, restored after"
: >"$T/passcode"
launch APP_MODE=ok DISABLE_PASSCODE=1; wait "$W"; expect_rc $? 0
[ -z "$(line 'app sees passcode')" ] || fail "passcode still set while the app ran"
[ -e "$T/passcode" ] || fail "passcode not restored"
check_restored ok

setup "STOP_RAM_JOBS=1: only running jobs are stopped, and exactly those restarted"
printf 'tmd\narchive\n' >"$T/running"
launch APP_MODE=ok STOP_RAM_JOBS=1; wait "$W"; expect_rc $? 0
[ "$(grep '^stop ' "$T/calls" | sort | tr '\n' ' ')" = "stop archive stop tmd " ] || fail "stopped: $(grep '^stop ' "$T/calls" | tr '\n' ' ')"
[ "$(grep '^start ' "$T/calls" | sort | tr '\n' ' ')" = "start archive start tmd " ] || fail "started: $(grep '^start ' "$T/calls" | tr '\n' ' ')"
check_restored ok

# /var/tmp is a small tmpfs on the Kindle. A marker path that is a directory cannot be written,
# just as when /var/tmp is full, without needing root to mount a tiny tmpfs here.
setup "the app cannot be copied: nothing touched, no half copy left"
printf '#!/bin/sh\nfor a; do last=$a; done\nhead -c 10 "$2" >"$last"; echo "cp: write error: No space left on device" >&2; exit 1\n' >"$T/bin/cp"; chmod 755 "$T/bin/cp"
launch APP_MODE=ok; wait "$W"; rc=$?
rm -f "$T/bin/cp"
if [ $rc != 1 ] || ! grep -q "is /var/tmp full" "$T/out"; then fail "rc $rc, $(cat "$T/out")"; fi
[ -z "$(line 'killall -STOP awesome')" ] || fail "took over anyway"
[ -z "$(line 'lipc-set-prop com.lab126.pillow disableEnablePillow disable')" ] || fail "pillow disabled anyway"
[ ! -e "$T/st/app" ] || fail "half copy left behind"
[ ! -e "$T/st/lock" ] || fail "lock left behind"
wait_for '[ -z "$(tagged)" ]' 5 || fail "processes left behind: $(tagged)"

setup "the jobs list cannot be written: the jobs are left running"
printf 'tmd\narchive\n' >"$T/running"
mkdir -p "$T/st/jobs"
launch APP_MODE=ok STOP_RAM_JOBS=1; wait "$W"; expect_rc $? 0
! grep -q '^stop ' "$T/calls" || fail "stopped without a record: $(grep '^stop ' "$T/calls" | tr '\n' ' ')"
rmdir "$T/st/jobs"
check_restored ok

setup "the passcode marker cannot be written: refused, passcode kept"
: >"$T/passcode"
mkdir -p "$T/st/passcode"
launch APP_MODE=ok DISABLE_PASSCODE=1; wait "$W"; rc=$?
if [ $rc != 1 ] || ! grep -q "is /var/tmp full" "$T/out"; then fail "rc $rc, $(cat "$T/out")"; fi
[ -e "$T/passcode" ] || fail "passcode removed without a marker"
[ -z "$(line 'app ok')" ] || fail "the app ran"
[ -z "$(line 'killall -STOP awesome')" ] || fail "took over anyway"
[ ! -e "$T/st/lock" ] || fail "lock left behind"
wait_for '[ -z "$(tagged)" ]' 5 || fail "processes left behind: $(tagged)"

setup "the screen dump is cut short: it does not go back on the screen"
CAT=$(command -v cat)
printf '#!/bin/sh\nif [ "$1" = "%s" ]; then head -c 3 "$1"; exit 1; fi\nexec %s "$@"\n' "$T/fb" "$CAT" >"$T/bin/cat"; chmod 755 "$T/bin/cat"
launch APP_MODE=ok; wait "$W"; expect_rc $? 0
rm -f "$T/bin/cat"
[ "$(cat "$T/fb")" = APPDRAW ] || fail "a half dump was put on the screen: '$(cat "$T/fb")'"
[ -n "$(line 'lipc-set-prop com.lab126.appmgrd start app://com.lab126.booklet.home')" ] || fail "home screen not started"
[ ! -e "$T/st/fb.dump" ] || fail "dump left behind"
[ ! -e "$T/st/lock" ] || fail "lock left behind"
wait_for '[ -z "$(tagged)" ]' 5 || fail "processes left behind: $(tagged)"

if [ $FAILS = 0 ]; then echo "kpw6-run.sh under $SHELL_CMD: all cases passed"; else echo "$FAILS failure(s)"; exit 1; fi
