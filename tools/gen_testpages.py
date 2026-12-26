#!/usr/bin/env python3
"""Generate synthetic manga-like test pages (no copyrighted content).

Writes to testdata/generated/:
  page_tall.jpg / .webp / _lossless.webp  1800x2560 single page (RGB JPEG like real sources)
  page_big.jpg                            2700x3840 large scan (exercises JPEG DCT scaling)
  spread.jpg                              3600x2560 double-page spread (wide)
  dark.jpg                                mostly-black page (ghosting / flash heuristics)
  scan.jpg                                1200x1704 page as a scanner sees it: gray, noisy
                                          paper (~232) and gray ink (~40) (auto-levels)
  color.jpg                               1200x1704 colour page: isoluminant red/green, skin,
                                          sky, coloured line art and text (colour-to-gray)
  crop01.png .. crop10.png                a book for the crop (device check): pages with
                                          mirrored white margins, most with a page number under
                                          the art, one with a shorter last row, one with a
                                          scanner's dark edge down its left, and a spread whose
                                          narrow gap between the pages is 60 px right of its middle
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


# The crop book's spread: where its pages meet (60 px right of the middle of 3600).
CROP_FOLD = 1860


def crop_pages():
    """The crop book: (name, image). Pages of 1800x2560 with the art (1560 wide) 140 px in from
    the outer side and 100 from the inner one, alternating as facing pages do."""
    out = []
    for k in range(1, 10):
        odd = k % 2 == 1
        short = 220 if k == 4 else 0
        art = page(1560, 2320 - short, f"crop {k}")
        img = Image.new("L", (1800, 2560), 255)
        img.paste(art, (140 if odd else 100, 120))
        d = ImageDraw.Draw(img)
        if k in (2, 3, 5, 6, 7, 8):
            # A page number under the art.
            d.text((880, 2470), str(k + 10), fill=0, font=font(48))
        if k == 9:
            # The scanner's lid down the left side, white paper inside it.
            d.rectangle((0, 0, 39, 2559), fill=25)
        out.append((f"crop{k:02d}.png", img))
    # The pages' panels 6 px either side of the fold: split in the middle, the left page would
    # lose 54 px of its art to the right half.
    spread = Image.new("L", (3600, 2560), 255)
    left = page(1800, 2320, "crop spread L").crop((0, 0, 1800 - 1800 // 30, 2320))
    right = page(1794, 2320, "crop spread R").crop((1794 // 30, 0, 1794, 2320))
    spread.paste(left, (CROP_FOLD - 6 - left.width, 120))
    spread.paste(right, (CROP_FOLD + 6, 120))
    out.append(("crop10.png", spread))
    return out


def scan_like(img, paper=232, ink=40, noise=5, seed=1):
    """What a scanner makes of a clean page: compressed tonal range, paper noise, soft edges."""
    import random
    from PIL import ImageFilter
    rnd = random.Random(seed)
    lut = [round(ink + (paper - ink) * v / 255) for v in range(256)]
    img = img.filter(ImageFilter.GaussianBlur(0.7)).point(lut)
    n = Image.new("L", img.size)
    n.putdata([max(0, min(255, 128 + round(rnd.gauss(0, noise)))) for _ in range(img.size[0] * img.size[1])])
    from PIL import ImageChops
    return ImageChops.add(img, n, offset=-128)


def color_page(w, h):
    """Synthetic colour page. Red (230,40,40) and green (0,150,60) have almost the same BT.601
    luma (~95), so plain luma conversion makes the bottom-left panel a flat field."""
    img = Image.new("RGB", (w, h), (255, 255, 255))
    d = ImageDraw.Draw(img)
    m = w // 30
    pw, ph = (w - 3 * m) // 2, (h - 4 * m) // 3
    boxes = [(m + c * (pw + m), m + r * (ph + m)) for r in range(3) for c in range(2)]
    # 1: sky gradient with a white cloud
    x, y = boxes[0]
    for k in range(ph):
        t = k / ph
        d.line((x, y + k, x + pw, y + k), fill=(int(70 + 120 * t), int(140 + 90 * t), 235))
    d.ellipse((x + pw * 0.2, y + ph * 0.3, x + pw * 0.8, y + ph * 0.6), fill=(250, 250, 250))
    # 2: skin-tone face shape with blush and hair
    x, y = boxes[1]
    d.rectangle((x, y, x + pw, y + ph), fill=(255, 236, 214))
    d.ellipse((x + pw * 0.15, y + ph * 0.1, x + pw * 0.85, y + ph * 0.95), fill=(246, 205, 176), outline=(90, 50, 40), width=4)
    d.ellipse((x + pw * 0.25, y + ph * 0.6, x + pw * 0.4, y + ph * 0.7), fill=(240, 160, 150))
    d.ellipse((x + pw * 0.6, y + ph * 0.6, x + pw * 0.75, y + ph * 0.7), fill=(240, 160, 150))
    d.pieslice((x + pw * 0.1, y, x + pw * 0.9, y + ph * 0.7), 180, 360, fill=(150, 80, 40))
    # 3: saturated swatches in a row (primaries/secondaries) on mid gray
    x, y = boxes[2]
    d.rectangle((x, y, x + pw, y + ph), fill=(128, 128, 128))
    cols = [(255, 0, 0), (255, 128, 0), (255, 230, 0), (0, 200, 0), (0, 160, 255), (40, 40, 255), (200, 0, 200)]
    sw = pw // len(cols)
    for i, c in enumerate(cols):
        d.rectangle((x + i * sw, y + ph * 0.2, x + (i + 1) * sw - 4, y + ph * 0.8), fill=c)
    # 4: coloured line art (blue lines on pale yellow)
    x, y = boxes[3]
    d.rectangle((x, y, x + pw, y + ph), fill=(255, 245, 200))
    for k in range(0, pw + ph, 24):
        d.line((x + k, y, x + k - ph, y + ph), fill=(60, 90, 200), width=3)
    # 5: isoluminant red text and shapes on green
    x, y = boxes[4]
    d.rectangle((x, y, x + pw, y + ph), fill=(0, 150, 60))
    d.ellipse((x + pw * 0.1, y + ph * 0.1, x + pw * 0.5, y + ph * 0.5), fill=(230, 40, 40))
    d.rectangle((x + pw * 0.55, y + ph * 0.55, x + pw * 0.9, y + ph * 0.9), fill=(230, 40, 40))
    d.text((x + pw * 0.1, y + ph * 0.62), "RED ON GREEN", fill=(230, 40, 40), font=font(round(w / 22)))
    # 6: dark scene: navy and maroon at similar luma, with a yellow light
    x, y = boxes[5]
    d.rectangle((x, y, x + pw, y + ph), fill=(30, 40, 110))
    d.rectangle((x + pw * 0.5, y, x + pw, y + ph), fill=(110, 30, 40))
    d.ellipse((x + pw * 0.4, y + ph * 0.35, x + pw * 0.6, y + ph * 0.65), fill=(255, 220, 80))
    for (bx, by) in boxes:
        d.rectangle((bx, by, bx + pw, by + ph), outline=(0, 0, 0), width=5)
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
    scan_like(page(1200, 1704, "scan 1200x1704")).convert("RGB").save(OUT / "scan.jpg", quality=80, subsampling=2)
    colour = color_page(1200, 1704)
    colour.save(OUT / "color.jpg", quality=85, subsampling=2)
    colour.save(OUT / "color.webp", quality=85)
    colour.save(OUT / "color_lossless.webp", lossless=True)
    colour.save(OUT / "color.png")
    # A webtoon-style strip: five panels with white gutters between them.
    strip = Image.new("L", (800, 5 * 1300 + 4 * 80), 255)
    for k in range(5):
        strip.paste(page(800, 1300, f"strip {k + 1}/5"), (0, k * 1380))
    strip.convert("RGB").save(OUT / "strip.jpg", quality=85, subsampling=2)
    for name, img in crop_pages():
        img.save(OUT / name)
    for p in sorted(OUT.iterdir()):
        print(f"{p.name}: {p.stat().st_size // 1024} KiB")


if __name__ == "__main__":
    main()
