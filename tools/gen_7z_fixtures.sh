#!/bin/sh
# The 7-Zip books under testdata/7z (src/sevenz.rs tests), made with 7-Zip (7z 23.01 here):
#   sh tools/gen_7z_fixtures.sh
# Pages are testdata/jpeg pictures under new names. Archive dates are fixed (-mtm=off and
# friends) so the files only change when this script does (all but locked.cb7: its salt is
# random).
set -eu
cd "$(dirname "$0")/.."
out=testdata/7z
src=$(mktemp -d)
trap 'rm -rf "$src"' EXIT
mkdir -p "$out" "$src/book" "$src/bomb" "$src/other1" "$src/other2" "$src/infolast"
cp testdata/jpeg/gray.jpg "$src/book/p1.jpg"
cp testdata/jpeg/rgb.jpg "$src/book/p2.jpg"
cp testdata/jpeg/huff.jpg "$src/book/p10.jpg"
printf '<?xml version="1.0"?>\n<ComicInfo><Manga>YesAndRightToLeft</Manga></ComicInfo>\n' >"$src/book/ComicInfo.xml"
z() { rm -f "$out/$1"; name=$1; shift; (cd "$src/$1" && shift && 7z a -bd -bso0 -mtm=off -mtc=off -mta=off "$@" "$OLDPWD/$out/$name" .); }
# Solid (7-Zip's default), LZMA2 at the default level.
z book.cb7 book
# One block for each file.
z nonsolid.cb7 book -ms=off
# The header not compressed, so a test can change the dictionary size it names.
z plainheader.cb7 book -mhc=off
# Compressions that are left out of the build: PPMd, and a password (AES).
z ppmd.cb7 book -m0=PPMd
z locked.cb7 book -pkpw6 -mhe=off
# Two more books with pages of their own (so their folders differ from book.cb7's).
cp testdata/jpeg/prog420.jpg "$src/other1/a.jpg"
cp testdata/jpeg/restart.jpg "$src/other1/b.jpg"
z other1.cb7 other1
cp testdata/jpeg/rgb420.jpg "$src/other2/a.jpg"
cp testdata/jpeg/rgb444.jpg "$src/other2/b.jpg"
z other2.cb7 other2
# ComicInfo.xml after the pages (names in digits sort first), saying left to right.
cp testdata/jpeg/optgray.jpg "$src/infolast/001.jpg"
cp testdata/jpeg/p12.jpg "$src/infolast/002.jpg"
printf '<?xml version="1.0"?>\n<ComicInfo><Manga>No</Manga></ComicInfo>\n' >"$src/infolast/ComicInfo.xml"
z infolast.cb7 infolast
# A decompression bomb: 300 MiB of zeros (a few tens of KB packed) before the pages, in their block.
cp testdata/jpeg/gray.jpg "$src/bomb/p1.jpg"
cp testdata/jpeg/rgb.jpg "$src/bomb/p2.jpg"
head -c 314572800 /dev/zero >"$src/bomb/0.bin"
z bomb.cb7 bomb
ls -l "$out"
