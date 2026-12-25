#!/bin/sh
# The TAR books under testdata/tar (src/tar.rs tests), made with GNU tar:
#   sh tools/gen_tar_fixtures.sh
# Pages are testdata/jpeg pictures under new names, one with a name over 100 bytes (GNU long
# name in gnu.cbt, pax path in pax.cbt) and one in Chinese. Owners and dates are fixed so the
# files only change when this script does.
set -eu
cd "$(dirname "$0")/.."
out=testdata/tar
src=$(mktemp -d)
trap 'rm -rf "$src"' EXIT
mkdir -p "$out" "$src/book"
long="第一卷/$(printf '%0120d' 0)_002.jpg"
mkdir -p "$src/book/第一卷"
cp testdata/jpeg/gray.jpg "$src/book/001.jpg"
cp testdata/jpeg/rgb.jpg "$src/book/$long"
cp testdata/jpeg/huff.jpg "$src/book/第一卷/第3页.jpg"
fixed="--owner=0 --group=0 --numeric-owner --mtime=2026-01-01 --sort=name"
# shellcheck disable=SC2086 # $fixed is several options
(cd "$src/book" && tar --format=gnu $fixed -cf "$OLDPWD/$out/gnu.cbt" .)
# shellcheck disable=SC2086
(cd "$src/book" && tar --format=pax $fixed --pax-option=exthdr.name=%d/PaxHeaders/%f,delete=atime,delete=ctime \
    -cf "$OLDPWD/$out/pax.cbt" .)
ls -l "$out"
