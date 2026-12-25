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
mkdir -p "$out" "$src/book" "$src/bomb" "$src/other1" "$src/other2" "$src/infolast" "$src/heic"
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
# Pictures only in a format read nowhere here (HEIC, as iPhones save them): the book says so.
printf 'not really a HEIC, only its name\n' >"$src/heic/p1.heic"
printf 'nor this one\n' >"$src/heic/p2.heic"
z heic.cb7 heic
# A decompression bomb: 300 MiB of zeros (a few tens of KB packed) before the pages, in their block.
cp testdata/jpeg/gray.jpg "$src/bomb/p1.jpg"
cp testdata/jpeg/rgb.jpg "$src/bomb/p2.jpg"
head -c 314572800 /dev/zero >"$src/bomb/0.bin"
z bomb.cb7 bomb
# CBZs (ZIP) whose pages 7-Zip packed with LZMA, one also with a stored page, in testdata/zip.
zout=testdata/zip
touch -d "2026-01-01 00:00:00" "$src"/book/*   # a ZIP keeps each file's time
zipz() { rm -f "$zout/$1"; name=$1; shift; (cd "$src/book" && 7z a -bd -bso0 -tzip -mtc=off "$@" "$OLDPWD/$zout/$name" p1.jpg p2.jpg p10.jpg ComicInfo.xml); }
zipz lzma.cbz -mm=LZMA
rm -f "$zout/mixed.cbz"
(cd "$src/book" && 7z a -bd -bso0 -tzip -mtc=off -mm=LZMA "$OLDPWD/$zout/mixed.cbz" p1.jpg p10.jpg && 7z a -bd -bso0 -tzip -mtc=off -mm=Copy "$OLDPWD/$zout/mixed.cbz" p2.jpg)
ls -l "$out" "$zout"
