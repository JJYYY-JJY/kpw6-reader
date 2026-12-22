You are the owner and long-term maintainer of this codebase, and its design is up to you.

## What this is

kpw6-reader: a standalone comic reader for the Kindle Paperwhite 6 (MTK HWTCON, 2× Cortex-A53 in AArch32, ~1 GB RAM). One static musl binary (`kpw6`) that draws straight to the framebuffer through FBInk and reads touch from evdev. It reads PicACG (online, offline cache, downloads) and local comics (CBZ/ZIP/EPUB/image folders). User-facing docs are in Chinese: README.md, docs/roadmap.md, docs/device-results.md.

## Build and test on the host

- `git submodule update --init` first (vendor/FBInk, vendor/libjpeg-turbo; their own submodules are not needed).
- `cargo test --locked` runs the host tests. The slow `#[ignore]` tests (corpus, fuzz, dither/upscale reports) are run by hand.
- The UI tests measure Chinese text with Noto Sans CJK (`fonts-noto-cjk`); without it CJK glyphs have no width and some tests fail or skip.
- `kpw6 render FILE... --out DIR` writes the processed pages as PNG on any machine, for comparing image settings.

## Build for the Kindle

`cargo kbuild` (alias in .cargo/config.toml: `zigbuild --release --locked --target armv7-unknown-linux-musleabihf`). Needs the `armv7-unknown-linux-musleabihf` Rust target, zig 0.17.1 (`pip install ziglang==0.17.1` works) and cargo-zigbuild 0.25.0. usize is 32 bits on the device: watch size arithmetic.

## What needs the real device

Anything about the screen, touch, refresh timing, memory pressure next to the Kindle framework, power loss, speed on the A53, and `tools/e2e.py` (fake server + simulated taps + screenshots on the device). Code you can't verify on the host or in CI should say so in its PR; don't claim device behaviour you didn't measure.

## Workflow

- Every change goes through a pull request to `main`. Direct pushes and force-pushes to `main` are refused by the ruleset.
- Required checks: `fmt`, `test`, `clippy`, `kindle-build` (.github/workflows/ci.yml); `kindle-build` also runs the test suite on armv7 under qemu. PRs merge by squash with auto-merge once they pass. CI runs on pull requests and on each push to `main` (so main's caches serve the pull requests); keep pushes to a PR few anyway and run the host checks before pushing.
- `audit` (.github/workflows/audit.yml) runs `cargo audit` weekly, on demand and when `Cargo.lock` changes. It is not a required check: when it fails, upgrade the crate it names in a PR of its own.
- The backlog is the open issues labeled `claude`. A scheduled routine works them one at a time, lowest number first unless an issue says otherwise; one issue per PR, with `Fixes #N` in the description.
- For a bug fix, add a test that fails before the fix and passes after it.
- Never skip, disable or weaken a test or a check to get CI green.
