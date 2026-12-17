#!/bin/sh
# kpw6-run.sh - run a standalone framebuffer app on a Kindle (upstart FW >= 5.7.2,
# "framework up" mode, e.g. PW6 @ 5.20.x), then give the screen/input back.
# POSIX sh / busybox ash. No awk on purpose: awk segfaults on FW 5.20.2 (koreader#16510).
#
#   sh kpw6-run.sh /mnt/us/myapp/myapp [args...]                  # foreground; SSH drop => restore
#   setsid sh /var/tmp/kpw6-run.sh /mnt/us/myapp/myapp </dev/null >/dev/null 2>&1 &   # detached
#
# Rescue from SSH:   sh /var/tmp/kpw6/rescue.sh            (uses recorded state)
#                    sh /var/tmp/kpw6/rescue.sh --force    (restore everything, ignore state; restarts
#                                                           only "statusbar", never jobs it did not record)
# No files left at all? Standalone one-liner ([OWN] composition of KOReader's restore commands;
# CONT awesome is done *first* here, unlike KOReader, because the state is unknown):
#   killall -TERM kpw6; killall -CONT awesome volumd; start statusbar; lipc-set-prop com.lab126.pillow disableEnablePillow enable; lipc-set-prop com.lab126.appmgrd start app://com.lab126.booklet.home; lipc-set-prop com.lab126.powerd preventScreenSaver 0; [ -f /var/tmp/kpw6/passcode ] && touch /var/local/system/userpasswdenabled
# Still wedged: stop lab126_gui; sleep 2; start lab126_gui   (KO 227/378 commands)  -- last resort: reboot
#
# The APP itself must: EVIOCGRAB only what it needs (pt_mt touch, optionally kindle-input-pt), never
# bd71828-pwrkey; exit promptly on SIGTERM; undo its own fb changes (rotate/grayscale ioctl, MTK
# fast mode via MXCFB_SET_UPDATE_FLAGS_MTK) before exiting -- the shell cannot undo those.
#
# Tags:  [KO file:line] = taken from KOReader (koreader/platform/kindle/koreader.sh unless noted)
#        [OWN]          = my own addition / inference, not from KOReader
#
# Env knobs:
#   DISABLE_PASSCODE=1  remove the device passcode while running (KOReader always does this) [KO 210-216]
#   STOP_RAM_JOBS=1     also stop KOReader's RAM-reclaim job list (default: only "statusbar")
#   APP_SIGNALS=1       app handles SIGUSR1 (= "do a full-screen flashing redraw now") [OWN protocol]
#                       (only `kpw6 flip` and `kpw6 pica ui` install the handler; others would be killed)
#   KEEP_AWAKE=1        reset powerd's t1 (screensaver) timer every 240 s       [KO autosuspend.koplugin]
#   KPW6_STATE, KPW6_FB, KPW6_PASSCODE_FILE   override paths (testing only)

set -u

ST=${KPW6_STATE:-/var/tmp/kpw6}          # [KO 11-22] keep state/binaries off the vfat+fuse /mnt/us
FB=${KPW6_FB:-/dev/fb0}
PASSFILE=${KPW6_PASSCODE_FILE:-/var/local/system/userpasswdenabled}
DISABLE_PASSCODE=${DISABLE_PASSCODE:-0}
STOP_RAM_JOBS=${STOP_RAM_JOBS:-0}
APP_SIGNALS=${APP_SIGNALS:-0}
KEEP_AWAKE=${KEEP_AWAKE:-0}
# [KO 78] minus otav3/otaupd: never touch the OTA updater jobs ('kb' deliberately absent, KO#8122)
RAM_JOBS="stored webreader kfxreader kfxview todo tmd rcm archive scanner"
# [OWN] Re-exec once with KPW6_TAG in the *exec-time* environment, so this shell, all its forked
# subshells and all exec'd children carry it in /proc/PID/environ; rescue.sh finds stragglers by it.
if [ "${KPW6_TAG:-}" != kpw6 ]; then KPW6_TAG=kpw6; export KPW6_TAG; exec sh "$0" "$@"; fi
[ $# -ge 1 ] || { echo "usage: $0 /path/to/app [args...]" >&2; exit 2; }
APP_SRC=$1; shift

mkdir -p "$ST" || exit 1
log() { echo "$(date '+%H:%M:%S') kpw6[$$]: $*" >>"$ST/log" 2>/dev/null; }

# ---------------------------------------------------------------- rescue.sh (single source of truth for restore)
# Written first, so that every later failure mode can be undone by running it. Idempotent.
write_rescue() {
    {
        echo '#!/bin/sh'
        echo "ST='$ST'; FB='$FB'; PASSFILE='$PASSFILE'"
        cat <<'EOF'
# kpw6 rescue: restore the Kindle UI. Safe to run any number of times.
FORCE=0; [ "${1:-}" = "--force" ] && FORCE=1
unset KPW6_TAG                       # our own children must not look like targets
log() { echo "$(date '+%H:%M:%S') rescue[$$]: $*" >>"$ST/log" 2>/dev/null; }
nap() { usleep "$1" 2>/dev/null || sleep 1; }
is_ours() { { tr '\000' '\n' <"/proc/$1/environ"; } 2>/dev/null | grep -qx 'KPW6_TAG=kpw6'; }
log "start (force=$FORCE, ppid=$PPID)"

# 1. powerd watcher first, gracefully: lipc-wait-event handles SIGINT  [KO base input/input-kindle.h:28-39]
p=$(cat "$ST/lwe.pid" 2>/dev/null); [ -n "$p" ] && is_ours "$p" && kill -INT "$p" 2>/dev/null
rm -f "$ST/lwe.pid"
# 2. every other tagged process (app, event handler, sentinel, keep-awake loop), except the
#    wrapper/sentinel that called us. Killing the app closes its evdev fds => kernel drops
#    EVIOCGRAB (linux drivers/input/evdev.c evdev_release -> evdev_ungrab).          [OWN]
victims=""
for d in /proc/[0-9]*; do
    p=${d#/proc/}
    [ "$p" = "$$" ] || [ "$p" = "$PPID" ] && continue
    is_ours "$p" && victims="$victims $p"
done
if [ -n "$victims" ]; then
    log "TERM:$victims"; kill -TERM $victims 2>/dev/null
    i=0; while [ $i -lt 30 ]; do
        alive=""; for p in $victims; do kill -0 "$p" 2>/dev/null && alive="$alive $p"; done
        [ -z "$alive" ] && break; nap 100000; i=$((i + 1))
    done
    [ -n "$alive" ] && { log "KILL:$alive"; kill -KILL $alive 2>/dev/null; }
fi
rm -f "$ST/app.pid" "$ST/handler.pid" "$ST/sentinel.pid" "$ST/keepawake.pid" "$ST/fifo"

# 3. resume volumd                                                                 [KO 357-361]
killall -CONT volumd 2>/dev/null; rm -f "$ST/volumd"
# 4. restart the upstart jobs we stopped (statusbar = KPP chrome status bar)       [KO 384-387]
# --force without a record only restarts statusbar: never start a job we did not stop.     [OWN]
if [ -f "$ST/jobs" ]; then jobs_to_start=$(cat "$ST/jobs"); elif [ $FORCE = 1 ]; then jobs_to_start=statusbar; else jobs_to_start=""; fi
for j in $jobs_to_start; do start "$j" >/dev/null 2>&1; done
rm -f "$ST/jobs"
# 5. resume the window manager                                                      [KO 390-393]
killall -CONT awesome 2>/dev/null; rm -f "$ST/awesome"
# 6. put the pre-launch screen content back, re-enable pillow, go home              [KO 394-401]
if [ -f "$ST/fb.dump" ]; then cat "$ST/fb.dump" >"$FB" 2>/dev/null; rm -f "$ST/fb.dump"; fi
if [ -f "$ST/pillow" ] || [ $FORCE = 1 ]; then
    lipc-set-prop com.lab126.pillow disableEnablePillow enable
    lipc-set-prop com.lab126.appmgrd start app://com.lab126.booklet.home
    rm -f "$ST/pillow"
fi
# 7. never leave powerd's keep-awake on (it outlives the process)    [KO plugins/keepalive.koplugin/main.lua:37-42]
if [ -f "$ST/preventss" ] || [ $FORCE = 1 ]; then lipc-set-prop com.lab126.powerd preventScreenSaver 0; rm -f "$ST/preventss"; fi
# 8. restore the passcode if we removed it                                          [KO 435-438]
if [ -f "$ST/passcode" ]; then touch "$PASSFILE"; rm -f "$ST/passcode"; fi
rm -rf "$ST/lock"
log "done"
EOF
    } >"$ST/rescue.sh.tmp" && mv -f "$ST/rescue.sh.tmp" "$ST/rescue.sh" && chmod 755 "$ST/rescue.sh"
}

# ---------------------------------------------------------------- preflight
version() {                                                                         # [KO 237-246]
    echo "$@" | {
        IFS=. read -r major minor patch _
        major="${major#"${major%%[!0]*}"}"
        minor="${minor#"${minor%%[!0]*}"}"
        patch="${patch#"${patch%%[!0]*}"}"
        echo $((${major:-0} * 1000000 + ${minor:-0} * 1000 + ${patch:-0}))
    }
}
[ -d /etc/upstart ] || [ -n "${KPW6_STATE:-}" ] || { echo "not an upstart Kindle" >&2; exit 1; }   # [KO libkohelper.sh:5-15]
FW_VERSION="$(grep '^Kindle 5' /etc/prettyversion.txt 2>&1 | sed -n -r 's/^(Kindle)([[:blank:]]*)([[:digit:]\.]*)(.*?)$/\3/p')"   # [KO 267]
if [ -z "${KPW6_STATE:-}" ] && [ "$(version "$FW_VERSION")" -lt "$(version "5.7.2")" ]; then
    echo "FW '$FW_VERSION' < 5.7.2: this recipe only implements KOReader's 'SIGSTOP awesome' path" >&2; exit 1
fi

# [OWN] Refuse unless the device is awake: taking over during screensaver/suspend would dump the
# screensaver as "pre-launch" content and powerd would suspend under us.
PSTATE=$(lipc-get-prop com.lab126.powerd state 2>/dev/null)
if [ -z "${KPW6_STATE:-}" ] && [ "$PSTATE" != active ]; then
    echo "device is not awake (powerd state '$PSTATE'): press the power button first" >&2; exit 1
fi

# ---------------------------------------------------------------- single instance (atomic lock)  [OWN]
is_ours() { { tr '\000' '\n' <"/proc/$1/environ"; } 2>/dev/null | grep -qx 'KPW6_TAG=kpw6'; }
if ! mkdir "$ST/lock" 2>/dev/null; then
    old=$(cat "$ST/lock/pid" 2>/dev/null)
    if [ -z "$old" ] || { [ "$old" != $$ ] && is_ours "$old"; }; then
        echo "already running (pid ${old:-?}); if it is not, run: sh $ST/rescue.sh" >&2; exit 1
    fi
    log "stale lock from pid $old, rescuing first"
    write_rescue || exit 1
    sh "$ST/rescue.sh"                     # also removes the lock
    rm -rf "$ST/lock"
    mkdir "$ST/lock" 2>/dev/null || { echo "lock race, try again" >&2; exit 1; }
fi
# [OWN] /var/tmp is a small tmpfs: if it is full, say so and stop before touching anything.
full() { echo "cannot write to $ST: is /var/tmp full? ($*)" >&2; }
# A failed redirection on ":" (a special builtin) would end the whole script: use "true".
mark() { true 2>/dev/null >"$ST/$1"; }
echo $$ >"$ST/lock/pid" || { full "lock"; rm -rf "$ST/lock"; exit 1; }
write_rescue || { full "rescue.sh"; rm -f "$ST/rescue.sh.tmp"; rm -rf "$ST/lock"; exit 1; }

# ---------------------------------------------------------------- traps + sentinel BEFORE touching anything [OWN]
# From here on every exit path runs rescue.sh (idempotent; also releases the lock).
CLEANED=""
# shellcheck disable=SC2317,SC2329  # called from the traps below
cleanup() {
    [ -n "$CLEANED" ] && return; CLEANED=1
    trap '' INT TERM HUP                      # do not get interrupted half-way through restoring
    log "cleanup"
    sh "$ST/rescue.sh"
}
trap 'cleanup' EXIT
trap 'cleanup; exit 129' HUP
trap 'cleanup; exit 130' INT
trap 'cleanup; exit 143' TERM
echo -1000 >"/proc/$$/oom_score_adj" 2>/dev/null                                     # [OWN] OOM killer: kill the app, not us

# Sentinel: if this wrapper is SIGKILLed (no trap runs), restore anyway. Started before the
# takeover so a kill in the middle of it is covered too.
WRAPPER=$$
(
    trap '' HUP INT
    while kill -0 "$WRAPPER" 2>/dev/null; do sleep 2; done
    [ -d "$ST/lock" ] && [ "$(cat "$ST/lock/pid" 2>/dev/null)" = "$WRAPPER" ] && sh "$ST/rescue.sh"
) &
echo $! >"$ST/sentinel.pid"

# Passcode inhibits outOfScreenSaver until validated, impossible while we hold input [KO 210-211]
if [ -f "$PASSFILE" ] && [ "$DISABLE_PASSCODE" != 1 ]; then
    echo "device passcode is enabled; re-run with DISABLE_PASSCODE=1 (restored on exit) or disable it" >&2; exit 1
fi

[ -x "$APP_SRC" ] || [ -f "$APP_SRC" ] || { echo "no such app: $APP_SRC" >&2; exit 1; }
APP_BIN="$ST/$(basename "$APP_SRC")"
# [KO 33-34, 150-154]; [OWN] a copy that failed half way is removed, so it does not keep using the RAM
if ! { cp -pf "$APP_SRC" "$APP_BIN" && chmod 755 "$APP_BIN"; }; then rm -f "$APP_BIN"; full "copying $APP_SRC"; exit 1; fi

case "$(lipc-get-prop com.lab126.blanket load 2>/dev/null)" in                         # [KO device.lua:329-353]
    *ad_screensaver*) SO=1 ;; *) SO=0 ;;
esac

log "takeover: FW=$FW_VERSION SO=$SO app=$APP_BIN"

# ---------------------------------------------------------------- takeover (KOReader order). Marker first, action second.
# [OWN] The action only if its marker was written: rescue.sh undoes only what is marked, and a
# full /var/tmp must not leave the passcode removed or a job stopped for good.
if [ -f "$PASSFILE" ]; then { mark passcode || { full "passcode"; exit 1; }; } && rm -f "$PASSFILE"; fi   # [KO 212-216]
cat "$FB" >"$ST/fb.dump" 2>/dev/null || rm -f "$ST/fb.dump"                          # [KO 265]; [OWN] no half dump
mark pillow && lipc-set-prop com.lab126.pillow disableEnablePillow disable        # [KO 273]
mark awesome; killall -STOP awesome                                                   # [KO 287] (rescue CONTs it anyway)
JOBS=""
[ -f /etc/upstart/statusbar.conf ] && JOBS="statusbar"                                # [KO 79-83] (PR #15846, PW6 5.17/5.19)
[ "$STOP_RAM_JOBS" = 1 ] && JOBS="$JOBS $RAM_JOBS"                                     # [KO 78]
for j in $JOBS; do                                                                    # [KO 309-311]
    # [OWN] only stop (and later restart) jobs that were actually running; record before stopping
    if command -v status >/dev/null 2>&1 && ! status "$j" 2>/dev/null | grep -q 'start/'; then continue; fi
    grep -qx "$j" "$ST/jobs" 2>/dev/null || echo "$j" 2>/dev/null >>"$ST/jobs" || { log "could not record $j, left running"; continue; }
    stop "$j" >/dev/null 2>&1
done
mark volumd;  killall -STOP volumd 2>/dev/null                                    # [KO 323-327] no USBMS while we run

# ---------------------------------------------------------------- powerd events [KO base input/input-kindle.h:144-151, device.lua:758-835]
rm -f "$ST/fifo"; mkfifo "$ST/fifo" || exit 1
lipc-wait-event -m -s 0 com.lab126.powerd \
    goingToScreenSaver,outOfScreenSaver,exitingScreenSaver,charging,notCharging,wakeupFromSuspend,readyToSuspend \
    >"$ST/fifo" 2>/dev/null &
echo $! >"$ST/lwe.pid"
poke_app() { [ "$APP_SIGNALS" = 1 ] && kill -USR1 "$(cat "$ST/app.pid" 2>/dev/null)" 2>/dev/null; }
(
    while read -r ev arg; do
        log "powerd: $ev ${arg:-}"
        case "$ev" in
            goingToScreenSaver)            # arg: 2=button, 4=hall/cover          [KO device.lua:751-756]
                # SO devices: let the stock ad screensaver draw                  [KO device.lua:767-772]
                [ "$SO" = 1 ] && killall -CONT awesome ;;
            outOfScreenSaver)              # arg: 1=button, 6=hall/cover
                if [ "$SO" = 1 ]; then
                    killall -STOP awesome; sleep 3; poke_app                     # [KO device.lua:819-828]
                else
                    poke_app; sleep 2; poke_app   # [OWN] 2nd pass for the post-hibernation "waking up" banner (KO device.lua:796-818, koreader#13813)
                fi ;;
        esac
    done <"$ST/fifo"
) &
echo $! >"$ST/handler.pid"

if [ "$KEEP_AWAKE" = 1 ]; then                       # [KO autosuspend.koplugin/main.lua:24,125-162 + powerd.lua:312-323]
    (   # NB: our grab hides touches from powerd, so its t1 (~10 min) idle timer would otherwise fire.
        while sleep 240; do
            # KOReader skips the reset while charging ("causes problems")
            [ "$(lipc-get-prop -i com.lab126.powerd isCharging 2>/dev/null)" = 1 ] && continue
            lipc-set-prop -i com.lab126.powerd touchScreenSaverTimeout 1 2>/dev/null
        done
    ) &
    echo $! >"$ST/keepawake.pid"
fi

# ---------------------------------------------------------------- run the app
# The APP itself must: open /dev/input/event1 (pt_mt) O_RDONLY|O_NONBLOCK|O_CLOEXEC and
# ioctl(fd, EVIOCGRAB=0x40044590, 1)  [KO base input/input.c:154-158]; leave event0 (bd71828-pwrkey) to powerd.
( echo 300 >/proc/self/oom_score_adj 2>/dev/null; exec "$APP_BIN" "$@" ) &           # [OWN] app is the preferred OOM victim
APP_PID=$!
echo "$APP_PID" >"$ST/app.pid"
log "app pid $APP_PID"
wait "$APP_PID"                     # interruptible by INT/TERM/HUP (trap runs, then we exit)
RC=$?
log "app exited rc=$RC"            # crash/OOM-kill (rc>=128) or normal exit: both fall through to the EXIT trap
exit "$RC"
