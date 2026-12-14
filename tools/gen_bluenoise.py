#!/usr/bin/env python3
"""Generate a 64x64 blue-noise threshold matrix with the void-and-cluster method.

Output: assets/bluenoise64.bin — 4096 bytes, row-major, values 0..255 (rank scaled).
Deterministic (fixed seed), so the committed file can be regenerated bit-for-bit.
"""
import sys
from pathlib import Path

import numpy as np

N = 64
SIGMA = 1.5
SEED = 20261213


def gaussian_kernel():
    # Toroidal Gaussian centred at (0, 0) so np.roll(kernel, (y, x)) centres it at (y, x).
    d = np.minimum(np.arange(N), N - np.arange(N)).astype(np.float64)
    d2 = d[:, None] ** 2 + d[None, :] ** 2
    return np.exp(-d2 / (2 * SIGMA**2))


def main():
    rng = np.random.default_rng(SEED)
    k = gaussian_kernel()
    centred = lambda y, x: np.roll(k, (y, x), axis=(0, 1))

    # Initial binary pattern: ~10% minority pixels.
    pattern = np.zeros((N, N), dtype=bool)
    ones = rng.choice(N * N, size=N * N // 10, replace=False)
    pattern.flat[ones] = True
    energy = np.zeros((N, N))
    for idx in ones:
        energy += centred(*divmod(int(idx), N))

    # Phase 0: relax into a well-spaced pattern.
    while True:
        e1 = np.where(pattern, energy, -np.inf)
        cy, cx = np.unravel_index(np.argmax(e1), e1.shape)  # tightest cluster
        pattern[cy, cx] = False
        energy -= centred(cy, cx)
        e0 = np.where(pattern, np.inf, energy)
        vy, vx = np.unravel_index(np.argmin(e0), e0.shape)  # largest void
        if (vy, vx) == (cy, cx):
            pattern[cy, cx] = True
            energy += centred(cy, cx)
            break
        pattern[vy, vx] = True
        energy += centred(vy, vx)

    rank = np.zeros((N, N), dtype=np.int64)
    ones_count = int(pattern.sum())

    # Phase 1: rank the initial points by repeatedly removing the tightest cluster.
    p, e = pattern.copy(), energy.copy()
    for r in range(ones_count - 1, -1, -1):
        e1 = np.where(p, e, -np.inf)
        y, x = np.unravel_index(np.argmax(e1), e1.shape)
        p[y, x] = False
        e -= centred(y, x)
        rank[y, x] = r

    # Phase 2+3: fill the largest void until full.
    p, e = pattern.copy(), energy.copy()
    for r in range(ones_count, N * N):
        e0 = np.where(p, np.inf, e)
        y, x = np.unravel_index(np.argmin(e0), e0.shape)
        p[y, x] = True
        e += centred(y, x)
        rank[y, x] = r

    out = (rank * 256 // (N * N)).astype(np.uint8)
    dest = Path(__file__).resolve().parent.parent / "assets" / "bluenoise64.bin"
    dest.parent.mkdir(parents=True, exist_ok=True)
    dest.write_bytes(out.tobytes())
    hist = np.bincount(out.ravel(), minlength=256)
    print(f"wrote {dest} ({out.size} bytes); per-level count min={hist.min()} max={hist.max()}")


if __name__ == "__main__":
    sys.exit(main())
