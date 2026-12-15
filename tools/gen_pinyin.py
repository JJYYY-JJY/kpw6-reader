#!/usr/bin/env python3
"""Make assets/pinyin.txt, the syllable -> characters table of the search screen's pinyin input,
from the m17n database's zh-py.mim (Debian/Ubuntu package m17n-db: /usr/share/m17n/zh-py.mim).

zh-py.mim is LGPL-2.1-or-later (m17n database, AIST); its map was generated from the Unicode
Unihan database (kMandarin, kHanyuPinlu) and that part is under the Unicode license. Characters
come most frequent first; here the ones in GB2312 (simplified) move ahead of the rest (mostly
traditional), each group keeping its order, so a syllable's first screen is not half variants.
Kept: the first 80 per syllable from the basic CJK block (U+4E00-U+9FFF, which the Kindle's fonts
draw), traditional ones included, since titles use both.

Usage: python3 -I tools/gen_pinyin.py [/usr/share/m17n/zh-py.mim] > assets/pinyin.txt
"""
import re
import sys

KEEP = 80

src = open(sys.argv[1] if len(sys.argv) > 1 else "/usr/share/m17n/zh-py.mim", encoding="utf-8").read()
body = src[src.index('(map\n  ("a" '):] if '(map\n  ("a" ' in src else src[src.index("(map"):]
print("# pinyin -> Chinese characters, most frequent first; made by tools/gen_pinyin.py from the")
print("# m17n database's zh-py.mim (LGPL-2.1-or-later, AIST; its map comes from the Unicode Unihan")
print("# database, kMandarin and kHanyuPinlu, under the Unicode license).")
n = 0
for m in re.finditer(r'^  \("([a-z]+)" \((("[^"]*"\s*)+)\)\)', body, re.M):
    syl = m.group(1)
    chars = "".join(re.findall(r'"([^"]*)"', m.group(2)))
    seen, out = set(), []
    for c in chars:
        if "一" <= c <= "鿿" and c not in seen:
            seen.add(c)
            out.append(c)
    def gb(c):
        try:
            c.encode("gb2312")
            return True
        except UnicodeEncodeError:
            return False
    out = [c for c in out if gb(c)] + [c for c in out if not gb(c)]
    if out:
        print(f"{syl}\t{''.join(out[:KEEP])}")
        n += 1
print(f"{n} syllables", file=sys.stderr)
