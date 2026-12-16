//! Hand-written FFI for FBInk, pinned to NiLuJe/FBInk master @ bab62e96716ef978dab52048eb4d1c79a8eecfa7
//! (2026-11-26, "Fix off-by-one argument in the eval dump on non-Kobo builds (#93)").
//! Every type/field below mirrors `fbink.h` at that commit, in declaration order:
//!   FBInkState  -> fbink.h:574-626   FBInkConfig -> fbink.h:629-678   FBInkRect -> fbink.h:732-738
//!   WFM_MODE_INDEX_E -> fbink.h:372-459   HW_DITHER_INDEX_E -> fbink.h:463-474   API -> fbink.h:760-1691
//! The library is built with -DFBINK_FOR_KINDLE -DFBINK_MINIMAL -DFBINK_WITH_DRAW [-DFBINK_WITH_IMAGE].
//! Struct layouts are checked at compile time against offsets measured from the real C header
//! (LP64 and ILP32 == armv7 EABI for these structs: no 64-bit members).
#![allow(non_camel_case_types, non_upper_case_globals, dead_code)]

use core::ffi::{c_char, c_int, c_long, c_short, c_uchar, c_ushort};
use core::mem::{align_of, offset_of, size_of};

// ---- Magic numbers (fbink.h:66-68) ----
/// Let FBInk open (and close) the fb for the duration of a single call.
pub const FBFD_AUTO: c_int = -1;
/// Pass to fbink_wait_for_* to wait on the marker of the last refresh sent by this process.
pub const LAST_MARKER: u32 = 0;

// ---- "Packed enum" typedefs: every one of these is a plain uint8_t/int8_t/int32_t in the ABI ----
pub type FBINK_TARGET_T = u8;
pub type FONT_INDEX_T = u8;
pub type ALIGN_INDEX_T = u8;
pub type FG_COLOR_INDEX_T = u8;
pub type BG_COLOR_INDEX_T = u8;
pub type WFM_MODE_INDEX_T = u8;
pub type HW_DITHER_INDEX_T = u8;
pub type CFA_MODE_INDEX_T = u8;
pub type NTX_ROTA_INDEX_T = u8;
pub type SUNXI_FORCE_ROTA_INDEX_T = i8;
pub type FBINK_PXFMT_INDEX_T = u8;
pub type MTK_SWIPE_DIRECTION_INDEX_T = u8;
pub type DEVICE_ID_T = u16;

// ---- FBINK_TARGET_E (fbink.h:83-93) ----
pub const FBINK_TARGET_LINUX: FBINK_TARGET_T = 0;
pub const FBINK_TARGET_KOBO: FBINK_TARGET_T = 1;
pub const FBINK_TARGET_KINDLE: FBINK_TARGET_T = 2;
pub const FBINK_TARGET_KINDLE_LEGACY: FBINK_TARGET_T = 3;
pub const FBINK_TARGET_CERVANTES: FBINK_TARGET_T = 4;
pub const FBINK_TARGET_REMARKABLE: FBINK_TARGET_T = 5;
pub const FBINK_TARGET_POCKETBOOK: FBINK_TARGET_T = 6;

// ---- Feature bits returned by fbink_features() (fbink.h:97-105) ----
pub const FBINK_FEATURE_MINIMAL: u32 = 0;
pub const FBINK_FEATURE_DRAW: u32 = 1 << 0;
pub const FBINK_FEATURE_BITMAP: u32 = 1 << 1;
pub const FBINK_FEATURE_FONTS: u32 = 1 << 2;
pub const FBINK_FEATURE_UNIFONT: u32 = 1 << 3;
pub const FBINK_FEATURE_OPENTYPE: u32 = 1 << 4;
pub const FBINK_FEATURE_IMAGE: u32 = 1 << 5;
pub const FBINK_FEATURE_BUTTON_SCAN: u32 = 1 << 6;
pub const FBINK_FEATURE_INPUT: u32 = 1 << 7;

// ---- Pen colors (palette indices, only used by fbink_cls via bg_color) ----
pub const FG_BLACK: FG_COLOR_INDEX_T = 0;
pub const FG_WHITE: FG_COLOR_INDEX_T = 15;
pub const BG_WHITE: BG_COLOR_INDEX_T = 0;
pub const BG_BLACK: BG_COLOR_INDEX_T = 15;

// ---- WFM_MODE_INDEX_E (fbink.h:372-459). Right column: what get_wfm_mode() sends on a Kindle MTK
// ---- (fbink.c:9017-9183, eink/mtk-kindle.h:102-134). Unlisted/unsupported indices fall back to AUTO.
pub const WFM_AUTO: WFM_MODE_INDEX_T = 0; //            -> 257 AUTO (GC16 if is_flashing)
pub const WFM_DU: WFM_MODE_INDEX_T = 1; //              -> 1  DU
pub const WFM_GC16: WFM_MODE_INDEX_T = 2; //            -> 2  GC16
pub const WFM_GC4: WFM_MODE_INDEX_T = 3; //             -> 2  (GC4 aliased to GC16 on Kindle)
pub const WFM_A2: WFM_MODE_INDEX_T = 4; //              -> 6  A2 (+EPDC_FLAG_FORCE_MONOCHROME unless dithering)
pub const WFM_GL16: WFM_MODE_INDEX_T = 5; //            -> 3  GL16
pub const WFM_REAGL: WFM_MODE_INDEX_T = 6; //           -> 4  GLR16 (REAGL)
pub const WFM_REAGLD: WFM_MODE_INDEX_T = 7; //          -> 5  GLD16 (REAGLD)
pub const WFM_GC16_FAST: WFM_MODE_INDEX_T = 8; //       -> 2  (same as GC16)
pub const WFM_GL16_FAST: WFM_MODE_INDEX_T = 9; //       -> 3  (same as GL16)
pub const WFM_DU4: WFM_MODE_INDEX_T = 10; //            -> 7  DU4
pub const WFM_GL4: WFM_MODE_INDEX_T = 11; //            -> 3  (GL16)
pub const WFM_GL16_INV: WFM_MODE_INDEX_T = 12; //       -> 3  (GL16)
pub const WFM_GCK16: WFM_MODE_INDEX_T = 13; //          -> 8  GCK16 (hasEclipseWfm on PW6)
pub const WFM_GLKW16: WFM_MODE_INDEX_T = 14; //         -> 9  GLKW16
pub const WFM_INIT: WFM_MODE_INDEX_T = 15; //           -> 0  INIT
pub const WFM_UNKNOWN: WFM_MODE_INDEX_T = 16;
pub const WFM_INIT2: WFM_MODE_INDEX_T = 17; //          reMarkable only
pub const WFM_A2IN: WFM_MODE_INDEX_T = 18; //           PocketBook only
pub const WFM_A2OUT: WFM_MODE_INDEX_T = 19; //          PocketBook only
pub const WFM_GC16HQ: WFM_MODE_INDEX_T = 20; //         PocketBook only
pub const WFM_GS16: WFM_MODE_INDEX_T = 21; //           PocketBook only
pub const WFM_GU16: WFM_MODE_INDEX_T = 22; //           Kobo sunxi only
pub const WFM_GLK16: WFM_MODE_INDEX_T = 23; //          Kobo sunxi only
pub const WFM_CLEAR: WFM_MODE_INDEX_T = 24; //          Kobo sunxi only
pub const WFM_GC4L: WFM_MODE_INDEX_T = 25; //           Kobo sunxi only
pub const WFM_GCC16: WFM_MODE_INDEX_T = 26; //          -> 14 GCC16 (Kaleido/CFA; Bellatrix4)
pub const WFM_GLRC16: WFM_MODE_INDEX_T = 27; //         -> 15 GLRC16 (Kaleido/CFA; Bellatrix4)
pub const WFM_GC16_PARTIAL: WFM_MODE_INDEX_T = 28; //   -> 10 (internal use)
pub const WFM_GCK16_PARTIAL: WFM_MODE_INDEX_T = 29; //  -> 11 (internal use)
pub const WFM_DUNM: WFM_MODE_INDEX_T = 30; //           -> 12 DUNM (DU for white-on-black)
pub const WFM_P2SW: WFM_MODE_INDEX_T = 31; //           -> 13 (internal, swipe animation)
pub const WFM_GCCK16: WFM_MODE_INDEX_T = 32; //         -> 16 (MTK + CFA nightmode)
pub const WFM_GLRCK16: WFM_MODE_INDEX_T = 33; //        -> 17 (MTK + CFA nightmode)
pub const WFM_MAX: WFM_MODE_INDEX_T = 255;

// ---- HW_DITHER_INDEX_E (fbink.h:463-474). On Kindle MTK any value != PASSTHROUGH just turns dithering on:
// ---- Bellatrix4 -> EPDC_FLAG_USE_DITHERING_Y1 for A2/DU, MTK_EPDC_FLAG_USE_DITHERING_Y4 otherwise (fbink.c:2643-2660).
pub const HWD_PASSTHROUGH: HW_DITHER_INDEX_T = 0;
pub const HWD_FLOYD_STEINBERG: HW_DITHER_INDEX_T = 1;
pub const HWD_ATKINSON: HW_DITHER_INDEX_T = 2;
pub const HWD_ORDERED: HW_DITHER_INDEX_T = 3;
pub const HWD_QUANT_ONLY: HW_DITHER_INDEX_T = 4;
pub const HWD_LEGACY: HW_DITHER_INDEX_T = 255;

// ---- CFA_MODE_INDEX_E (fbink.h:478-491); ignored by refresh_kindle_mtk (only the Kobo MTK path reads it, fbink.c:3373).
pub const CFA_DEFAULT: CFA_MODE_INDEX_T = 0;

// ---- FBINK_PXFMT_INDEX_E (fbink.h:555-569) ----
pub const FBINK_PXFMT_UNKNOWN: FBINK_PXFMT_INDEX_T = 0;
pub const FBINK_PXFMT_Y4: FBINK_PXFMT_INDEX_T = 4;
pub const FBINK_PXFMT_Y8: FBINK_PXFMT_INDEX_T = 8;
pub const FBINK_PXFMT_BGR565: FBINK_PXFMT_INDEX_T = 16;
pub const FBINK_PXFMT_RGB565: FBINK_PXFMT_INDEX_T = 17;
pub const FBINK_PXFMT_BGR24: FBINK_PXFMT_INDEX_T = 24;
pub const FBINK_PXFMT_RGB24: FBINK_PXFMT_INDEX_T = 25;
pub const FBINK_PXFMT_BGRA: FBINK_PXFMT_INDEX_T = 32;
pub const FBINK_PXFMT_RGBA: FBINK_PXFMT_INDEX_T = 33;
pub const FBINK_PXFMT_BGR32: FBINK_PXFMT_INDEX_T = 34;
pub const FBINK_PXFMT_RGB32: FBINK_PXFMT_INDEX_T = 35;

// ---- Misc ----
pub const FORCE_ROTA_NOTSUP: SUNXI_FORCE_ROTA_INDEX_T = -128; // value of sunxi_force_rota on Kindle
pub const MTK_SWIPE_DIR_DOWN: MTK_SWIPE_DIRECTION_INDEX_T = 0;
pub const MTK_SWIPE_DIR_UP: MTK_SWIPE_DIRECTION_INDEX_T = 1;
pub const MTK_SWIPE_DIR_LEFT: MTK_SWIPE_DIRECTION_INDEX_T = 2;
pub const MTK_SWIPE_DIR_RIGHT: MTK_SWIPE_DIRECTION_INDEX_T = 3;

/// fbink.h:574-626. Output-only. ALWAYS zero-initialize before fbink_get_state():
/// on non-Kobo builds `is_tolino` is never written (fbink.c:5975-5982), and reading
/// an uninitialised byte as a Rust `bool` is UB.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FBInkState {
    pub user_hz: c_long,
    pub font_name: *const c_char,
    pub view_width: u32,
    pub view_height: u32,
    pub screen_width: u32,
    pub screen_height: u32,
    pub scanline_stride: u32,
    pub bpp: u32,
    pub inverted_grayscale: bool,
    pub device_name: [c_char; 32],
    pub device_codename: [c_char; 32],
    pub device_platform: [c_char; 32],
    pub device_id: DEVICE_ID_T,
    pub pen_fg_color: u8,
    pub pen_bg_color: u8,
    pub screen_dpi: c_ushort,
    pub font_w: c_ushort,
    pub font_h: c_ushort,
    pub max_cols: c_ushort,
    pub max_rows: c_ushort,
    pub view_hori_origin: u8,
    pub view_vert_origin: u8,
    pub view_vert_offset: u8,
    pub fontsize_mult: u8,
    pub glyph_width: u8,
    pub glyph_height: u8,
    pub is_perfect_fit: bool,
    pub is_mtk: bool,
    pub is_sunxi: bool,
    pub is_tolino: bool,
    pub sunxi_has_fbdamage: bool,
    pub sunxi_force_rota: SUNXI_FORCE_ROTA_INDEX_T,
    pub is_kindle_legacy: bool,
    pub is_kobo_non_mt: bool,
    pub unreliable_wait_for: bool,
    pub can_wake_epdc: bool,
    pub ntx_boot_rota: u8,
    pub ntx_rota_quirk: NTX_ROTA_INDEX_T,
    pub rotation_map: [u8; 4],
    pub touch_swap_axes: bool,
    pub touch_mirror_x: bool,
    pub touch_mirror_y: bool,
    pub is_ntx_quirky_landscape: bool,
    pub current_rota: u8,
    pub can_rotate: bool,
    pub can_hw_invert: bool,
    pub has_eclipse_wfm: bool,
    pub has_color_panel: bool,
    pub pixel_format: FBINK_PXFMT_INDEX_T,
    pub can_wait_for_submission: bool,
}

impl Default for FBInkState {
    fn default() -> Self {
        // SAFETY: every field is an integer, bool, byte array or raw pointer; all-zero is valid for each.
        unsafe { core::mem::zeroed() }
    }
}

/// fbink.h:629-678. "Perfectly sane when fully zero-initialized" (fbink.h:628).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FBInkConfig {
    pub row: c_short,
    pub col: c_short,
    pub fontmult: u8,
    pub fontname: FONT_INDEX_T,
    pub is_inverted: bool,
    pub is_flashing: bool,
    pub is_cleared: bool,
    pub is_centered: bool,
    pub hoffset: c_short,
    pub voffset: c_short,
    pub is_halfway: bool,
    pub is_padded: bool,
    pub is_rpadded: bool,
    pub fg_color: FG_COLOR_INDEX_T,
    pub bg_color: BG_COLOR_INDEX_T,
    pub is_overlay: bool,
    pub is_bgless: bool,
    pub is_fgless: bool,
    pub no_viewport: bool,
    pub is_verbose: bool,
    pub is_quiet: bool,
    pub ignore_alpha: bool,
    pub halign: ALIGN_INDEX_T,
    pub valign: ALIGN_INDEX_T,
    pub scaled_width: c_short,
    pub scaled_height: c_short,
    pub wfm_mode: WFM_MODE_INDEX_T,
    pub dithering_mode: HW_DITHER_INDEX_T,
    pub sw_dithering: bool,
    pub cfa_mode: CFA_MODE_INDEX_T,
    pub is_nightmode: bool,
    pub no_refresh: bool,
    pub no_merge: bool,
    pub is_animated: bool,
    pub saturation_boost: u8,
    pub to_syslog: bool,
}

impl Default for FBInkConfig {
    fn default() -> Self {
        // SAFETY: all-zero is the documented default (WFM_AUTO, HWD_PASSTHROUGH, black on white, ...).
        unsafe { core::mem::zeroed() }
    }
}

/// fbink.h:732-738. NOTE: left (x) comes before top (y), unlike mxcfb_rect / fbink_refresh().
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FBInkRect {
    pub left: c_ushort,
    pub top: c_ushort,
    pub width: c_ushort,
    pub height: c_ushort,
}

// Return convention (fbink.h:756-757, fbink_internal.h:476): EXIT_SUCCESS (0) or a negative errno,
// e.g. -ENOSYS (-38) when a feature is compiled out (fbink_print_raw_data without FBINK_WITH_IMAGE).
// Symbols come from libfbink.a, emitted by cc::Build::compile("fbink") in build.rs.
unsafe extern "C" {
    pub fn fbink_version() -> *const c_char; // fbink.h:760
    pub fn fbink_target() -> FBINK_TARGET_T; // fbink.h:764
    pub fn fbink_features() -> u32; // fbink.h:768
    pub fn fbink_open() -> c_int; // fbink.h:773
    pub fn fbink_close(fbfd: c_int) -> c_int; // fbink.h:779
    pub fn fbink_init(fbfd: c_int, fbink_cfg: *const FBInkConfig) -> c_int; // fbink.h:808
    pub fn fbink_state_dump(fbink_cfg: *const FBInkConfig); // fbink.h:812 (stdout; fixed in bab62e9 for Kindle)
    pub fn fbink_get_state(fbink_cfg: *const FBInkConfig, fbink_state: *mut FBInkState); // fbink.h:817
    pub fn fbink_refresh(
        fbfd: c_int,
        region_top: u32,
        region_left: u32,
        region_width: u32,
        region_height: u32,
        fbink_cfg: *const FBInkConfig,
    ) -> c_int; // fbink.h:953 (0x0@0,0 => full screen; honors wfm_mode, dithering_mode, is_nightmode, is_flashing)
    pub fn fbink_refresh_rect(fbfd: c_int, rect: *const FBInkRect, fbink_cfg: *const FBInkConfig) -> c_int; // fbink.h:963
    pub fn fbink_wait_for_submission(fbfd: c_int, marker: u32) -> c_int; // fbink.h:976
    pub fn fbink_wait_for_complete(fbfd: c_int, marker: u32) -> c_int; // fbink.h:987
    pub fn fbink_get_last_marker() -> u32; // fbink.h:1023
    pub fn fbink_reinit(fbfd: c_int, fbink_cfg: *const FBInkConfig) -> c_int; // fbink.h:1077
    pub fn fbink_update_verbosity(fbink_cfg: *const FBInkConfig); // fbink.h:1084
    pub fn fbink_print_raw_data(
        fbfd: c_int,
        data: *const c_uchar,
        w: c_int,
        h: c_int,
        len: usize, // size_t
        x_off: c_short,
        y_off: c_short,
        fbink_cfg: *const FBInkConfig,
    ) -> c_int; // fbink.h:1197 (-ENOSYS unless built with FBINK_WITH_IMAGE)
    pub fn fbink_cls(
        fbfd: c_int,
        fbink_cfg: *const FBInkConfig,
        rect: *const FBInkRect, // may be NULL => full screen
        no_rota: bool,
    ) -> c_int; // fbink.h:1225 (needs FBINK_WITH_DRAW)
    pub fn fbink_get_fb_pointer(fbfd: c_int, buffer_size: *mut usize) -> *mut c_uchar; // fbink.h:1477 (not with FBFD_AUTO)
    pub fn fbink_fill_rect_gray(
        fbfd: c_int,
        fbink_cfg: *const FBInkConfig,
        rect: *const FBInkRect,
        no_rota: bool,
        y: u8,
    ) -> c_int; // fbink.h:1535 (needs FBINK_WITH_DRAW)
    pub fn fbink_wait_for_any_complete(fbfd: c_int) -> c_int; // fbink.h:1662 (Kindle MTK; returns bytes written (>=0) on success)
    pub fn fbink_mtk_toggle_auto_reagl(fbfd: c_int, toggle: bool) -> c_int; // fbink.h:1681
}

// ---- Layout guard, generated from the C compiler on fbink.h @ bab62e9 (validate/layout_table.txt). ----
// (ILP32 numbers were measured with gcc -m32; identical to armv7 EABI here since no member is 64-bit.)
const fn abi(ilp32: usize, lp64: usize) -> usize {
    if cfg!(target_pointer_width = "64") {
        lp64
    } else {
        ilp32
    }
}
const _: () = {
    assert!(size_of::<FBInkConfig>() == abi(42, 42), "sizeof FBInkConfig");
    assert!(align_of::<FBInkConfig>() == abi(2, 2), "alignof FBInkConfig");
    assert!(size_of::<FBInkState>() == abi(180, 192), "sizeof FBInkState");
    assert!(align_of::<FBInkState>() == abi(4, 8), "alignof FBInkState");
    assert!(size_of::<FBInkRect>() == abi(8, 8), "sizeof FBInkRect");
    assert!(align_of::<FBInkRect>() == abi(2, 2), "alignof FBInkRect");
    assert!(offset_of!(FBInkConfig, row) == abi(0, 0), "FBInkConfig.row");
    assert!(offset_of!(FBInkConfig, col) == abi(2, 2), "FBInkConfig.col");
    assert!(offset_of!(FBInkConfig, fontmult) == abi(4, 4), "FBInkConfig.fontmult");
    assert!(offset_of!(FBInkConfig, fontname) == abi(5, 5), "FBInkConfig.fontname");
    assert!(offset_of!(FBInkConfig, is_inverted) == abi(6, 6), "FBInkConfig.is_inverted");
    assert!(offset_of!(FBInkConfig, is_flashing) == abi(7, 7), "FBInkConfig.is_flashing");
    assert!(offset_of!(FBInkConfig, is_cleared) == abi(8, 8), "FBInkConfig.is_cleared");
    assert!(offset_of!(FBInkConfig, is_centered) == abi(9, 9), "FBInkConfig.is_centered");
    assert!(offset_of!(FBInkConfig, hoffset) == abi(10, 10), "FBInkConfig.hoffset");
    assert!(offset_of!(FBInkConfig, voffset) == abi(12, 12), "FBInkConfig.voffset");
    assert!(offset_of!(FBInkConfig, is_halfway) == abi(14, 14), "FBInkConfig.is_halfway");
    assert!(offset_of!(FBInkConfig, is_padded) == abi(15, 15), "FBInkConfig.is_padded");
    assert!(offset_of!(FBInkConfig, is_rpadded) == abi(16, 16), "FBInkConfig.is_rpadded");
    assert!(offset_of!(FBInkConfig, fg_color) == abi(17, 17), "FBInkConfig.fg_color");
    assert!(offset_of!(FBInkConfig, bg_color) == abi(18, 18), "FBInkConfig.bg_color");
    assert!(offset_of!(FBInkConfig, is_overlay) == abi(19, 19), "FBInkConfig.is_overlay");
    assert!(offset_of!(FBInkConfig, is_bgless) == abi(20, 20), "FBInkConfig.is_bgless");
    assert!(offset_of!(FBInkConfig, is_fgless) == abi(21, 21), "FBInkConfig.is_fgless");
    assert!(offset_of!(FBInkConfig, no_viewport) == abi(22, 22), "FBInkConfig.no_viewport");
    assert!(offset_of!(FBInkConfig, is_verbose) == abi(23, 23), "FBInkConfig.is_verbose");
    assert!(offset_of!(FBInkConfig, is_quiet) == abi(24, 24), "FBInkConfig.is_quiet");
    assert!(offset_of!(FBInkConfig, ignore_alpha) == abi(25, 25), "FBInkConfig.ignore_alpha");
    assert!(offset_of!(FBInkConfig, halign) == abi(26, 26), "FBInkConfig.halign");
    assert!(offset_of!(FBInkConfig, valign) == abi(27, 27), "FBInkConfig.valign");
    assert!(offset_of!(FBInkConfig, scaled_width) == abi(28, 28), "FBInkConfig.scaled_width");
    assert!(offset_of!(FBInkConfig, scaled_height) == abi(30, 30), "FBInkConfig.scaled_height");
    assert!(offset_of!(FBInkConfig, wfm_mode) == abi(32, 32), "FBInkConfig.wfm_mode");
    assert!(offset_of!(FBInkConfig, dithering_mode) == abi(33, 33), "FBInkConfig.dithering_mode");
    assert!(offset_of!(FBInkConfig, sw_dithering) == abi(34, 34), "FBInkConfig.sw_dithering");
    assert!(offset_of!(FBInkConfig, cfa_mode) == abi(35, 35), "FBInkConfig.cfa_mode");
    assert!(offset_of!(FBInkConfig, is_nightmode) == abi(36, 36), "FBInkConfig.is_nightmode");
    assert!(offset_of!(FBInkConfig, no_refresh) == abi(37, 37), "FBInkConfig.no_refresh");
    assert!(offset_of!(FBInkConfig, no_merge) == abi(38, 38), "FBInkConfig.no_merge");
    assert!(offset_of!(FBInkConfig, is_animated) == abi(39, 39), "FBInkConfig.is_animated");
    assert!(offset_of!(FBInkConfig, saturation_boost) == abi(40, 40), "FBInkConfig.saturation_boost");
    assert!(offset_of!(FBInkConfig, to_syslog) == abi(41, 41), "FBInkConfig.to_syslog");
    assert!(offset_of!(FBInkState, user_hz) == abi(0, 0), "FBInkState.user_hz");
    assert!(offset_of!(FBInkState, font_name) == abi(4, 8), "FBInkState.font_name");
    assert!(offset_of!(FBInkState, view_width) == abi(8, 16), "FBInkState.view_width");
    assert!(offset_of!(FBInkState, view_height) == abi(12, 20), "FBInkState.view_height");
    assert!(offset_of!(FBInkState, screen_width) == abi(16, 24), "FBInkState.screen_width");
    assert!(offset_of!(FBInkState, screen_height) == abi(20, 28), "FBInkState.screen_height");
    assert!(offset_of!(FBInkState, scanline_stride) == abi(24, 32), "FBInkState.scanline_stride");
    assert!(offset_of!(FBInkState, bpp) == abi(28, 36), "FBInkState.bpp");
    assert!(offset_of!(FBInkState, inverted_grayscale) == abi(32, 40), "FBInkState.inverted_grayscale");
    assert!(offset_of!(FBInkState, device_name) == abi(33, 41), "FBInkState.device_name");
    assert!(offset_of!(FBInkState, device_codename) == abi(65, 73), "FBInkState.device_codename");
    assert!(offset_of!(FBInkState, device_platform) == abi(97, 105), "FBInkState.device_platform");
    assert!(offset_of!(FBInkState, device_id) == abi(130, 138), "FBInkState.device_id");
    assert!(offset_of!(FBInkState, pen_fg_color) == abi(132, 140), "FBInkState.pen_fg_color");
    assert!(offset_of!(FBInkState, pen_bg_color) == abi(133, 141), "FBInkState.pen_bg_color");
    assert!(offset_of!(FBInkState, screen_dpi) == abi(134, 142), "FBInkState.screen_dpi");
    assert!(offset_of!(FBInkState, font_w) == abi(136, 144), "FBInkState.font_w");
    assert!(offset_of!(FBInkState, font_h) == abi(138, 146), "FBInkState.font_h");
    assert!(offset_of!(FBInkState, max_cols) == abi(140, 148), "FBInkState.max_cols");
    assert!(offset_of!(FBInkState, max_rows) == abi(142, 150), "FBInkState.max_rows");
    assert!(offset_of!(FBInkState, view_hori_origin) == abi(144, 152), "FBInkState.view_hori_origin");
    assert!(offset_of!(FBInkState, view_vert_origin) == abi(145, 153), "FBInkState.view_vert_origin");
    assert!(offset_of!(FBInkState, view_vert_offset) == abi(146, 154), "FBInkState.view_vert_offset");
    assert!(offset_of!(FBInkState, fontsize_mult) == abi(147, 155), "FBInkState.fontsize_mult");
    assert!(offset_of!(FBInkState, glyph_width) == abi(148, 156), "FBInkState.glyph_width");
    assert!(offset_of!(FBInkState, glyph_height) == abi(149, 157), "FBInkState.glyph_height");
    assert!(offset_of!(FBInkState, is_perfect_fit) == abi(150, 158), "FBInkState.is_perfect_fit");
    assert!(offset_of!(FBInkState, is_mtk) == abi(151, 159), "FBInkState.is_mtk");
    assert!(offset_of!(FBInkState, is_sunxi) == abi(152, 160), "FBInkState.is_sunxi");
    assert!(offset_of!(FBInkState, is_tolino) == abi(153, 161), "FBInkState.is_tolino");
    assert!(offset_of!(FBInkState, sunxi_has_fbdamage) == abi(154, 162), "FBInkState.sunxi_has_fbdamage");
    assert!(offset_of!(FBInkState, sunxi_force_rota) == abi(155, 163), "FBInkState.sunxi_force_rota");
    assert!(offset_of!(FBInkState, is_kindle_legacy) == abi(156, 164), "FBInkState.is_kindle_legacy");
    assert!(offset_of!(FBInkState, is_kobo_non_mt) == abi(157, 165), "FBInkState.is_kobo_non_mt");
    assert!(offset_of!(FBInkState, unreliable_wait_for) == abi(158, 166), "FBInkState.unreliable_wait_for");
    assert!(offset_of!(FBInkState, can_wake_epdc) == abi(159, 167), "FBInkState.can_wake_epdc");
    assert!(offset_of!(FBInkState, ntx_boot_rota) == abi(160, 168), "FBInkState.ntx_boot_rota");
    assert!(offset_of!(FBInkState, ntx_rota_quirk) == abi(161, 169), "FBInkState.ntx_rota_quirk");
    assert!(offset_of!(FBInkState, rotation_map) == abi(162, 170), "FBInkState.rotation_map");
    assert!(offset_of!(FBInkState, touch_swap_axes) == abi(166, 174), "FBInkState.touch_swap_axes");
    assert!(offset_of!(FBInkState, touch_mirror_x) == abi(167, 175), "FBInkState.touch_mirror_x");
    assert!(offset_of!(FBInkState, touch_mirror_y) == abi(168, 176), "FBInkState.touch_mirror_y");
    assert!(offset_of!(FBInkState, is_ntx_quirky_landscape) == abi(169, 177), "FBInkState.is_ntx_quirky_landscape");
    assert!(offset_of!(FBInkState, current_rota) == abi(170, 178), "FBInkState.current_rota");
    assert!(offset_of!(FBInkState, can_rotate) == abi(171, 179), "FBInkState.can_rotate");
    assert!(offset_of!(FBInkState, can_hw_invert) == abi(172, 180), "FBInkState.can_hw_invert");
    assert!(offset_of!(FBInkState, has_eclipse_wfm) == abi(173, 181), "FBInkState.has_eclipse_wfm");
    assert!(offset_of!(FBInkState, has_color_panel) == abi(174, 182), "FBInkState.has_color_panel");
    assert!(offset_of!(FBInkState, pixel_format) == abi(175, 183), "FBInkState.pixel_format");
    assert!(offset_of!(FBInkState, can_wait_for_submission) == abi(176, 184), "FBInkState.can_wait_for_submission");
    assert!(offset_of!(FBInkRect, left) == abi(0, 0), "FBInkRect.left");
    assert!(offset_of!(FBInkRect, top) == abi(2, 2), "FBInkRect.top");
    assert!(offset_of!(FBInkRect, width) == abi(4, 4), "FBInkRect.width");
    assert!(offset_of!(FBInkRect, height) == abi(6, 6), "FBInkRect.height");
};
