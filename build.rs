// Builds two vendored C libraries with the cc crate (through zig cc under cargo-zigbuild):
//
// 1. A minimal, static, Kindle-only FBInk from the vendor/FBInk submodule
//    (NiLuJe/FBInk @ bab62e96716ef978dab52048eb4d1c79a8eecfa7).
//    File list + defines == `make staticlib KINDLE=true MINIMAL=true DRAW=true` (FBInk Makefile).
//    fbink.c is a unity build: it #includes fbink_device_id.c, fbink_input_scan.c, ... — never
//    compile those separately. Only libc is needed at link time.
//
// 2. The libjpeg-turbo decoder from the vendor/libjpeg-turbo submodule (3.2.1,
//    7b4993786d856cbccabfc0ed2f923ba000e326cc) plus csrc/jpeg_gray.c, the setjmp-based shim that
//    src/img/decode.rs calls. libjpeg-turbo normally needs CMake; the headers CMake would
//    generate are hand-written in csrc/turbo/. On 32-bit Arm the Neon intrinsics SIMD code is
//    compiled in (IDCT incl. the reduced 4x4/2x2 ones used by DCT-domain scaling); elsewhere
//    (host tests) the plain C code is used. libjpeg-turbo's own test suite expects the same
//    MD5s from its Neon and C islow and reduced-size IDCTs, so host results carry over.
use std::{env, path::PathBuf};

fn main() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    println!("cargo:rerun-if-changed=build.rs");
    build_fbink(&manifest.join("vendor/FBInk"));
    build_jpeg(&manifest);
}

fn build_fbink(fbink: &std::path::Path) {
    for f in ["fbink.c", "fbink.h", "fbink_internal.h", "fbink_device_id.c", "eink/mtk-kindle.h"] {
        println!("cargo:rerun-if-changed={}", fbink.join(f).display());
    }
    assert!(fbink.join("fbink.c").is_file(), "FBInk sources missing: run `git submodule update --init vendor/FBInk`");
    cc::Build::new()
        .include(fbink)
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

/// Decoder half of libjpeg-turbo's JPEG_SOURCES (CMakeLists.txt). Files listed with a precision
/// are compiled once per data precision through src/wrapper/<name>-<bits>.c, as upstream does;
/// jdmaster.c references every precision, and 12-bit lossy / 16-bit lossless files then decode
/// instead of failing at link time. The linker only keeps what is reachable.
const JPEG_COMMON: &[&str] = &[
    "jcomapi.c",
    "jdapimin.c",
    "jdatasrc.c",
    "jdhuff.c",
    "jdinput.c",
    "jdlhuff.c",
    "jdmarker.c",
    "jdmaster.c",
    "jdphuff.c",
    "jerror.c",
    "jmemmgr.c",
    "jmemnobs.c",
    "jaricom.c",
    "jdarith.c",
];
const JPEG_8_12_16: &[&str] =
    &["jdapistd", "jdcolor", "jddiffct", "jdlossls", "jdmainct", "jdpostct", "jdsample", "jutils"];
const JPEG_8_12: &[&str] =
    &["jdcoefct", "jddctmgr", "jdmerge", "jidctflt", "jidctfst", "jidctint", "jidctred", "jquant1", "jquant2"];
/// simd/CMakeLists.txt SIMD_SOURCES for Arm. Encoder kernels are included because simd/jsimd.c
/// references them; --gc-sections drops them again.
const JPEG_NEON: &[&str] = &[
    "arm/jccolor-neon.c",
    "arm/jcgray-neon.c",
    "arm/aarch32/jchuff-neon.c",
    "arm/jcphuff-neon.c",
    "arm/jcsample-neon.c",
    "arm/jdcolor-neon.c",
    "arm/jdmerge-neon.c",
    "arm/jdsample-neon.c",
    "arm/jfdctfst-neon.c",
    "arm/jfdctint-neon.c",
    "arm/jidctfst-neon.c",
    "arm/jidctint-neon.c",
    "arm/jidctred-neon.c",
    "arm/jquanti-neon.c",
];

fn build_jpeg(manifest: &std::path::Path) {
    let turbo = manifest.join("vendor/libjpeg-turbo");
    let cfg = manifest.join("csrc/turbo");
    let shim = manifest.join("csrc/jpeg_gray.c");
    println!("cargo:rerun-if-changed={}", cfg.display());
    println!("cargo:rerun-if-changed={}", shim.display());
    println!("cargo:rerun-if-changed={}", turbo.join("src").display());
    println!("cargo:rerun-if-changed={}", turbo.join("simd").display());
    assert!(
        turbo.join("src/jdhuff.c").is_file(),
        "libjpeg-turbo sources missing: run `git submodule update --init vendor/libjpeg-turbo`"
    );
    let src = turbo.join("src");
    let neon = env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("arm");

    let mut b = cc::Build::new();
    // Generated headers first, so nothing picks up a stray jconfig.h from the system.
    b.include(&cfg).include(&src).define("NDEBUG", None).warnings(false).opt_level(3);
    for f in JPEG_COMMON {
        b.file(src.join(f));
    }
    for f in JPEG_8_12_16 {
        for bits in [8, 12, 16] {
            b.file(src.join(format!("wrapper/{f}-{bits}.c")));
        }
    }
    for f in JPEG_8_12 {
        for bits in [8, 12] {
            b.file(src.join(format!("wrapper/{f}-{bits}.c")));
        }
    }
    b.file(&shim);
    if neon {
        // cc adds -mfpu=vfpv3-d16 for armv7 hard-float, which would disable Neon; a later -mfpu
        // wins. The PW6 is a Cortex-A53 (ARMv8 AArch32), and the Rust side already assumes Neon
        // via target-cpu=cortex-a53. Defining __ARM_NEON__ for every file also makes
        // simd/arm/aarch32/jsimdcpu.c report Neon without parsing /proc/cpuinfo.
        b.define("KPW6_JPEG_NEON", None).flag("-mfpu=neon-fp-armv8");
        // The armv7 musl binary is a static non-PIE executable, so position-independent code
        // only costs registers and GOT loads (~4% of decode time on the PW6).
        b.pic(false);
        let simd = turbo.join("simd");
        b.include(&simd).file(simd.join("jsimd.c")).file(simd.join("arm/aarch32/jsimdcpu.c"));
        for f in JPEG_NEON {
            b.file(simd.join(f));
        }
    }
    b.compile("jpegturbo");
}
