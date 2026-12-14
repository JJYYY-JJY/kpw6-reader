#!/usr/bin/env python3
"""Generate synthetic manga-like test pages (no copyrighted content).

Writes to testdata/generated/:
  page_tall.jpg / .webp / _lossless.webp  1800x2560 single page (RGB JPEG like real sources)
  page_big.jpg                            2700x3840 large scan (exercises JPEG DCT scaling)
  spread.jpg                              3600x2560 double-page spread (wide)
  dark.jpg                                mostly-black page (ghosting / flash heuristics)
Each page has: panel borders, screentone (halftone dots at 45°, several densities and
line frequencies), smooth gradients, fine hatching, solid black, and text.
"""
import math
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

OUT = Path(__file__).resolve().parent.parent / "testdata" / "generated"


def font(size):
    try:
        return ImageFont.load_default(size=size)
    except TypeError:  # very old Pillow
        return ImageFont.load_default()


def screentone(w, h, period, coverage, angle_deg=45):
    """Halftone dot field: dots on a rotated grid, radius chosen for the given ink coverage."""
    img = Image.new("L", (w, h), 255)
    d = ImageDraw.Draw(img)
    r = period * math.sqrt(coverage / math.pi)
    a = math.radians(angle_deg)
    ca, sa = math.cos(a), math.sin(a)
    span = int((w + h) / period) + 2
    for i in range(-span, span):
        for j in range(-span, span):
            x = (i * ca - j * sa) * period
            y = (i * sa + j * ca) * period
            if -r <= x <= w + r and -r <= y <= h + r:
                d.ellipse((x - r, y - r, x + r, y + r), fill=0)
    return img


def hatching(w, h, spacing, width=1):
    img = Image.new("L", (w, h), 255)
    d = ImageDraw.Draw(img)
    for x in range(-h, w, spacing):
        d.line((x, 0, x + h, h), fill=0, width=width)
    return img


def gradient(w, h):
    img = Image.new("L", (w, h))
    img.putdata([int(255 * x / (w - 1)) for _ in range(h) for x in range(w)])
    return img


def page(w, h, label, dark=False):
    img = Image.new("L", (w, h), 0 if dark else 255)
    d = ImageDraw.Draw(img)
    m = w // 30
    s = w / 1800  # scale relative to the 1800px reference page
    ink, paper = (255, 0) if dark else (0, 255)
    # 2x3 panel grid
    cols, rows = 2, 3
    pw, ph = (w - 3 * m) // cols, (h - 4 * m) // rows
    panels = [(m + c * (pw + m), m + r * (ph + m), pw, ph) for r in range(rows) for c in range(cols)]
    fills = [
        screentone(pw, ph, period=round(6 * s), coverage=0.15),   # light tone, fine
        screentone(pw, ph, period=round(9 * s), coverage=0.40),   # mid tone, coarse
        gradient(pw, ph),
        hatching(pw, ph, spacing=max(3, round(5 * s)), width=max(1, round(s))),
        screentone(pw, ph, period=round(5 * s), coverage=0.60),   # dark tone, very fine (moiré bait)
        None,                                                      # text + solid black panel
    ]
    for (x, y, pw_, ph_), f in zip(panels, fills):
        if f is not None and not dark:
            img.paste(f, (x, y))
        elif f is None:
            d.rectangle((x, y, x + pw_ // 2, y + ph_), fill=ink)
            fs = round(46 * s)
            for k, line in enumerate(["KPW6 READER", "TEST PAGE", label, "0123456789", "abcdefghijklmnop"]):
                d.text((x + pw_ // 2 + m // 2, y + m + k * int(fs * 1.4)), line, fill=ink, font=font(fs))
        d.rectangle((x, y, x + pw_, y + ph_), outline=ink, width=max(3, round(6 * s)))
    # thin speech-balloon outline across panels
    d.ellipse((w * 0.35, h * 0.30, w * 0.65, h * 0.40), fill=paper, outline=ink, width=max(2, round(4 * s)))
    d.text((w * 0.40, h * 0.34), label, fill=ink, font=font(round(40 * s)))
    return img


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    tall = page(1800, 2560, "tall 1800x2560")
    tall.convert("RGB").save(OUT / "page_tall.jpg", quality=85, subsampling=2)
    tall.save(OUT / "page_tall.webp", quality=80)
    tall.save(OUT / "page_tall_lossless.webp", lossless=True)
    page(2700, 3840, "big 2700x3840").convert("RGB").save(OUT / "page_big.jpg", quality=85, subsampling=2)
    left, right = page(1800, 2560, "spread L"), page(1800, 2560, "spread R")
    spread = Image.new("L", (3600, 2560), 255)
    spread.paste(left, (0, 0))
    spread.paste(right, (1800, 0))
    spread.convert("RGB").save(OUT / "spread.jpg", quality=85, subsampling=2)
    page(1800, 2560, "dark page", dark=True).convert("RGB").save(OUT / "dark.jpg", quality=85, subsampling=2)
    for p in sorted(OUT.iterdir()):
        print(f"{p.name}: {p.stat().st_size // 1024} KiB")


if __name__ == "__main__":
    main()
