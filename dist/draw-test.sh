#!/bin/sh
# Non-interactive drawing tests; run through the wrapper:  sh kpw6-run.sh /mnt/us/kpw6/draw-test.sh
K=/mnt/us/kpw6/kpw6; P=/mnt/us/kpw6/pages
echo "== show (bn, tent, GC16 no flash / flash, bayer, none, REAGL)"
$K show $P/page_tall.jpg --hold 2
$K show $P/page_tall.jpg --flash --hold 2
$K show $P/page_tall.jpg --dither bayer --hold 2
$K show $P/page_tall.jpg --dither none --hold 2
$K show $P/dark.jpg --wfm REAGL --hold 2
$K show $P/spread.jpg --wfm GL16 --hold 2
echo "== sweep"
$K sweep $P/page_tall.jpg
$K cls
