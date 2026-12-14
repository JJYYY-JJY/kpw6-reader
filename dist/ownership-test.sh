#!/bin/sh
# Screen-ownership probe (needs no compiled binary): draw a marker with the device's own FBInk,
# then watch the visible framebuffer for SECS seconds and report whether anything else redrew it.
# Run it through the wrapper to test takeover:   sh kpw6-run.sh /mnt/us/kpw6/ownership-test.sh 60
# Run it bare as the control (framework active): sh /mnt/us/kpw6/ownership-test.sh 60
# Do not touch the screen while it runs (this probe does not grab touch input).
SECS=${1:-60}
FBINK=/var/local/kmc/bin/fbink
W=1272; H=1696   # visible part of /dev/fb0 (stride 1272, 8bpp)

snap() { dd if=/dev/fb0 bs=$W count=$H 2>/dev/null | md5sum | cut -d' ' -f1; }

$FBINK -q -k -f -w
$FBINK -q -m -M -S 3 -w "KPW6 OWNERSHIP TEST"
$FBINK -q -m -y 2 -w "watching ${SECS}s - do not touch"
sleep 1
ref=$(snap)
echo "t=0 ref=$ref"
changes=0; t=0
while [ $t -lt "$SECS" ]; do
    sleep 5; t=$((t + 5))
    cur=$(snap)
    if [ "$cur" != "$ref" ]; then
        changes=$((changes + 1)); echo "t=${t}s CHANGED"; ref=$cur
    else
        echo "t=${t}s unchanged"
    fi
done
echo "RESULT: $changes change(s) in ${SECS}s"
