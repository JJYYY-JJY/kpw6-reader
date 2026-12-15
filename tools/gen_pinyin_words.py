#!/usr/bin/env python3
"""Make assets/pinyin_words.txt, the words (2+ characters) of the search screen's pinyin input,
most frequent first, one "word<TAB>pinyin" per line (pinyin without separators, "v" for ü).

Sources, both from libime (fcitx5's input method library; Debian/Ubuntu packages libime-data,
libime-data-language-model and, for the dump tools, libime-bin), LGPL-2.1-or-later:
  - the pinyin dictionary sc.dict (words and their pinyin, no frequencies):
      libime_pinyindict -d /usr/share/libime/sc.dict sc.txt
  - the prediction table of its language model (log10 probabilities of word pairs):
      libime_prediction -d /usr/lib/x86_64-linux-gnu/libime/zh_CN.lm.predict predict.txt
A word's frequency is estimated as the larger of the summed probabilities of the pairs it starts
and of those it ends; words in no pair are left out (they are rare: about 27000 of 266000 words
are kept). Only words drawn from the basic CJK block (which the Kindle's fonts cover).

Usage: python3 -I tools/gen_pinyin_words.py sc.txt predict.txt > assets/pinyin_words.txt
"""
import collections
import math
import sys

sc, predict = sys.argv[1], sys.argv[2]

pairs = collections.defaultdict(list)
for line in open(predict, encoding="utf-8", errors="replace"):
    try:
        key, score = line.rsplit(" ", 1)
        a, b = key.split("|", 1)
        score = float(score)
    except ValueError:
        continue
    pairs[a].append(score)
    pairs[b].append(score)


def log_sum(xs):
    m = max(xs)
    return m + math.log10(sum(10 ** (x - m) for x in xs))


freq = {w: log_sum(v) for w, v in pairs.items()}

words = {}
for line in open(sc, encoding="utf-8"):
    parts = line.split()
    if len(parts) < 2:
        continue
    w, py = parts[0], parts[1]
    if 2 <= len(w) <= 8 and all("一" <= c <= "鿿" for c in w) and w in freq and w not in words:
        words[w] = py.replace("'", "")

print("# Words for pinyin input, most frequent first. Made by tools/gen_pinyin_words.py from libime")
print("# (https://github.com/fcitx/libime) data: sc.dict and zh_CN.lm.predict, LGPL-2.1-or-later.")
n = 0
for w in sorted(words, key=lambda w: (-freq[w], w)):
    print(f"{w}\t{words[w]}")
    n += 1
print(f"{n} words", file=sys.stderr)
