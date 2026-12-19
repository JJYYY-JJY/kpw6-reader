#!/usr/bin/env python3
"""Generate the small JPEG fixtures in testdata/jpeg/ used by the decoder tests (src/img/decode.rs).

PIL writes the common kinds (baseline/progressive, 4:2:0/4:2:2/4:4:4, grayscale, Adobe CMYK).
Arithmetic coding, restart markers, 12-bit and lossless files need an encoder PIL does not have,
so this builds cjpeg from vendor/libjpeg-turbo with the host gcc first (no CMake: same hand-written
config headers as build.rs, plus arithmetic encoding).

Sizes are odd on purpose (partial MCUs on both edges). Everything is deterministic.

With --corpus, it instead writes page-sized variants of the tools/gen_testpages.py pages
(baseline/progressive, 4:2:0/4:2:2/4:4:4/grayscale, odd sizes, one larger than any test page) as
testdata/generated/x_*.jpg, for the ignored `corpus` test in src/img/decode.rs.
"""
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from PIL import Image, ImageDraw, ImageFilter

ROOT = Path(__file__).resolve().parent.parent
TURBO = ROOT / "vendor" / "libjpeg-turbo"
OUT = ROOT / "testdata" / "jpeg"
W, H = 45, 37


def source():
    """Manga-ish RGB test card: ink lines, a gradient, halftone dots, a coloured block."""
    img = Image.new("RGB", (W, H), (255, 255, 255))
    d = ImageDraw.Draw(img)
    for x in range(W):
        d.line((x, 24, x, H - 1), fill=(x * 255 // (W - 1),) * 3)
    for y in range(2, 20, 4):
        for x in range(2 + (y // 4) % 2 * 2, 26, 4):
            d.ellipse((x - 1, y - 1, x + 1, y + 1), fill=(0, 0, 0))
    d.rectangle((28, 2, 42, 20), fill=(200, 40, 30))
    d.line((0, 0, W - 1, 22), fill=(0, 0, 0), width=1)
    d.rectangle((30, 6, 40, 10), fill=(20, 60, 220))
    return img


def smooth():
    """Low-frequency picture (gradients, soft disc) on which a reduced IDCT and an area average
    of the full decode must agree closely."""
    w, h = 101, 77
    img = Image.new("L", (w, h))
    img.putdata([int(40 + 150 * x / (w - 1) + 60 * ((y - h / 2) / h) ** 2) for y in range(h) for x in range(w)])
    disc = Image.new("L", (w, h), 0)
    ImageDraw.Draw(disc).ellipse((20, 15, 70, 60), fill=255)
    disc = disc.filter(ImageFilter.GaussianBlur(6))
    return Image.composite(Image.new("L", (w, h), 230), img, disc)


def strip():
    """A long strip (webtoon), 200x3200: 360-row panels between 40-row white gutters, with ink
    lines, a gradient and red/green blocks of about equal luma (so colour decoding picks
    weights), for the tests of zooming a strip screen from only its rows."""
    w, h = 200, 3200
    img = Image.new("RGB", (w, h), (255, 255, 255))
    d = ImageDraw.Draw(img)
    for k, y in enumerate(range(0, h, 400)):
        for x in range(w):
            d.line((x, y, x, y + 359), fill=(60 + (x + k * 7) % w * 170 // w,) * 3)
        d.rectangle((20, y + 40, 90, y + 150), fill=(200, 60, 60))
        d.rectangle((110, y + 40, 180, y + 150), fill=(40, 150, 40))
        for i in range(3):
            d.line((0, y + 180 + i * 50, w - 1, y + 200 + i * 40 + k), fill=(0, 0, 0), width=2)
    return img


def build_cjpeg(tmp):
    """Compile cjpeg (PPM/PGM input only) and return its path."""
    cfg = tmp / "cfg"
    cfg.mkdir()
    for name in ("jconfig.h", "jconfigint.h", "jversion.h"):
        text = (ROOT / "csrc" / "turbo" / name).read_text()
        text = text.replace("/* #undef C_ARITH_CODING_SUPPORTED */", "#define C_ARITH_CODING_SUPPORTED 1")
        (cfg / name).write_text(text)
    cmake = (TURBO / "CMakeLists.txt").read_text()
    lib = re.search(r"set\(JPEG_SOURCES (.*?)\)", cmake, re.S).group(1).split()
    lib += ["src/jaricom.c", "src/jcarith.c", "src/jdarith.c"]
    objs = []
    for i, src in enumerate(lib):
        obj = tmp / f"{i}.o"
        subprocess.run(["gcc", "-O1", "-w", "-c", "-I", str(cfg), "-I", str(TURBO / "src"), str(TURBO / src), "-o", str(obj)], check=True)
        objs.append(str(obj))
    subprocess.run(["ar", "rcs", str(tmp / "libjpeg.a"), *objs], check=True)
    exe = tmp / "cjpeg"
    tool = ["src/cjpeg.c", "src/cdjpeg.c", "src/rdswitch.c", "src/wrapper/rdppm-8.c", "src/wrapper/rdppm-12.c", "src/wrapper/rdppm-16.c"]
    subprocess.run(["gcc", "-O1", "-w", "-DPPM_SUPPORTED", "-I", str(cfg), "-I", str(TURBO / "src"),
                    *[str(TURBO / t) for t in tool], str(tmp / "libjpeg.a"), "-o", str(exe)], check=True)
    return exe


def pgm16(img, path):
    """16-bit binary PGM with v16 = v8 * 257, so lossless 16-bit decodes back to v8 exactly."""
    data = bytearray()
    for v in img.tobytes():
        data += (v * 257).to_bytes(2, "big")
    path.write_bytes(f"P5\n{img.width} {img.height}\n65535\n".encode() + bytes(data))


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    src = source()
    gray = src.convert("L")
    src.save(OUT / "src.ppm")
    gray.save(OUT / "src_gray.pgm")

    q = dict(quality=90)
    src.save(OUT / "rgb420.jpg", subsampling=2, **q)
    src.save(OUT / "rgb422.jpg", subsampling=1, **q)
    src.save(OUT / "rgb444.jpg", subsampling=0, **q)
    src.save(OUT / "prog420.jpg", subsampling=2, progressive=True, **q)
    gray.save(OUT / "gray.jpg", **q)
    gray.save(OUT / "proggray.jpg", progressive=True, **q)
    src.convert("CMYK").save(OUT / "cmyk.jpg", **q)  # PIL writes Adobe-style inverted CMYK
    smooth().convert("RGB").save(OUT / "smooth.jpg", quality=95, subsampling=2)
    # Gray pixels in an RGB file with optimised Huffman tables: one chroma DC and one AC symbol,
    # which the decoder takes as "no colour here" (and skips the chroma).
    gray.convert("RGB").save(OUT / "optgray.jpg", subsampling=2, optimize=True, **q)
    strip().save(OUT / "strip420.jpg", subsampling=2, quality=80)
    strip().convert("L").save(OUT / "strip_gray.jpg", quality=80)

    with tempfile.TemporaryDirectory() as t:
        tmp = Path(t)
        cjpeg = build_cjpeg(tmp)
        pgm16(gray, tmp / "gray16.pgm")

        def enc(name, *args, inp=OUT / "src.ppm"):
            subprocess.run([str(cjpeg), *args, "-outfile", str(OUT / name), str(inp)], check=True)

        enc("huff.jpg", "-quality", "90")
        # Same quantized coefficients, other entropy coding / scan layout: must decode identically.
        enc("arith.jpg", "-quality", "90", "-arithmetic")
        enc("arith_prog.jpg", "-quality", "90", "-arithmetic", "-progressive")
        enc("restart.jpg", "-quality", "90", "-restart", "1")
        enc("rgb.jpg", "-quality", "90", "-rgb")
        enc("p12.jpg", "-quality", "90", "-precision", "12")
        enc("lossless_gray.jpg", "-lossless", "1", inp=OUT / "src_gray.pgm")
        enc("lossless_rgb.jpg", "-lossless", "1")
        enc("lossless16.jpg", "-precision", "16", "-lossless", "1", inp=tmp / "gray16.pgm")
    for f in sorted(OUT.iterdir()):
        print(f"{f.name:20} {f.stat().st_size:6} bytes")


def corpus():
    gen = ROOT / "testdata" / "generated"
    if not (gen / "page_big.jpg").is_file():
        exit("run tools/gen_testpages.py first")
    tall = Image.open(gen / "page_tall.jpg").convert("RGB")
    big = Image.open(gen / "page_big.jpg").convert("RGB")
    spread = Image.open(gen / "spread.jpg").convert("RGB")
    out = {
        "x_base444_odd.jpg": (tall.crop((0, 0, 1799, 2557)), dict(quality=85, subsampling=0)),
        "x_prog420_odd.jpg": (tall.crop((10, 7, 1787, 2538)), dict(quality=80, subsampling=2, progressive=True)),
        "x_gray_odd.jpg": (tall.convert("L").crop((0, 0, 1001, 1413)), dict(quality=90)),
        "x_proggray_big.jpg": (big.convert("L").crop((0, 0, 2699, 3839)), dict(quality=75, progressive=True)),
        "x_422.jpg": (tall.crop((0, 0, 1500, 2111)), dict(quality=88, subsampling=1)),
        "x_big444prog.jpg": (big, dict(quality=92, subsampling=0, progressive=True)),
        "x_small.jpg": (tall.resize((899, 1281), Image.LANCZOS), dict(quality=85)),
        "x_wide_odd.jpg": (spread.crop((0, 0, 3599, 2559)), dict(quality=85, subsampling=2)),
        "x_huge.jpg": (big.resize((4100, 5831), Image.LANCZOS), dict(quality=80, subsampling=2)),
    }
    for name, (img, opts) in out.items():
        img.save(gen / name, **opts)
        print(f"{name:20} {img.width}x{img.height}")


if __name__ == "__main__":
    if sys.argv[1:] == ["--corpus"]:
        corpus()
    else:
        shutil.which("gcc") or exit("needs gcc")
        main()
