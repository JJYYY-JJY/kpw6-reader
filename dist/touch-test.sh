#!/bin/sh
# Interactive tests; run through the wrapper:  sh kpw6-run.sh /mnt/us/kpw6/touch-test.sh
K=/mnt/us/kpw6/kpw6; P=/mnt/us/kpw6/pages
echo "== touch (tap corners, centre, anywhere)"
$K touch --secs "${TOUCH_SECS:-40}"
echo "== flip (RTL: tap left = next, right = back, swipe, top-centre = quit)"
$K flip $P/page_tall.jpg $P/page_big.jpg $P/dark.jpg $P/page_tall.webp $P/spread.jpg $P/page_tall_lossless.webp --secs 30
