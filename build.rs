// Builds a minimal, static, Kindle-only FBInk from the vendor/FBInk submodule
// (NiLuJe/FBInk @ bab62e96716ef978dab52048eb4d1c79a8eecfa7).
// File list + defines == `make staticlib KINDLE=true MINIMAL=true DRAW=true` (FBInk Makefile).
// fbink.c is a unity build: it #includes fbink_device_id.c, fbink_input_scan.c, ... — never
// compile those separately. Only libc is needed at link time.
use std::{env, path::PathBuf};

fn main() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let fbink = manifest.join("vendor/FBInk");
    println!("cargo:rerun-if-changed=build.rs");
    for f in ["fbink.c", "fbink.h", "fbink_internal.h", "fbink_device_id.c", "eink/mtk-kindle.h"] {
        println!("cargo:rerun-if-changed={}", fbink.join(f).display());
    }
    assert!(
        fbink.join("fbink.c").is_file(),
        "FBInk sources missing: run `git submodule update --init vendor/FBInk`"
    );
    cc::Build::new()
        .include(&fbink)
        .file(fbink.join("fbink.c"))
        .file(fbink.join("cutef8/utf8.c"))
        .file(fbink.join("cutef8/dfa.c"))
        .define("NDEBUG", None)
        .define("_REENTRANT", Some("1"))
        .define("_GNU_SOURCE", None)
        .define("FBINK_FOR_KINDLE", None)
        .define("FBINK_MINIMAL", None)
        .define("FBINK_WITH_DRAW", None)
        .define("FBINK_VERSION", Some("\"bab62e9\""))
        .flag_if_supported("-fno-sanitize=undefined")
        .warnings(false)
        .compile("fbink");

    // NEON resample kernels (portable C fallback on other targets, e.g. host unit tests).
    println!("cargo:rerun-if-changed=src/img/simd.c");
    let mut simd = cc::Build::new();
    simd.file("src/img/simd.c").opt_level(3).flag_if_supported("-fno-sanitize=undefined");
    if env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("arm") {
        // Cortex-A53 in AArch32: NEON + VFPv4 (matches -C target-cpu=cortex-a53 for the Rust side).
        simd.flag("-mcpu=cortex-a53").flag("-mfpu=neon-fp-armv8");
    }
    simd.compile("kpw6simd");
}
