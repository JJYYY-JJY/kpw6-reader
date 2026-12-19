/* Resample kernel for kpw6 (see src/img/pipeline.rs: resample_rect).
 *
 * Written in C because ARM NEON intrinsics are still unstable in Rust (stdarch_arm_neon_intrinsics)
 * and LLVM does not vectorize the horizontal dot products by itself. Without __ARM_NEON (host
 * builds, unit tests) the portable loops produce the same results.
 *
 * Arithmetic contract, identical to the Rust oracle `resample_generic` (all values non-negative):
 *   horizontal: mid = clamp((sum_k src[xs+k] * xw[k] + 2^7) >> 8, 0, 255 << 6)
 *   vertical:   out = clamp((sum_k mid[ys+k] * yw[k] + 2^19) >> 20, 0, 255)
 * Weights are <= 2^14 and intermediates <= 255 << 6, so every product fits int16 x int16 -> int32
 * and every sum fits int32.
 *
 * The A53 is in-order: each NEON loop computes 8-16 independent outputs per iteration so the
 * scheduler can hide load/multiply latency instead of stalling on one dependency chain.
 */
#include <stddef.h>
#include <stdint.h>
#include <string.h>
#ifdef __ARM_NEON
#include <arm_neon.h>
#endif
#ifdef __ARM_FEATURE_CRC32
#include <arm_acle.h>
#endif

#define MID_MAX (255 << 6)

static inline uint16_t h_one(const uint8_t *row, uint32_t s, const int16_t *w, size_t n) {
    int32_t a = 0;
    for (size_t k = 0; k < n; k++) a += (int32_t)row[s + k] * w[k];
    a = (a + (1 << 7)) >> 8;
    return (uint16_t)(a < 0 ? 0 : a > MID_MAX ? MID_MAX : a);
}

static inline uint8_t v_one(const uint16_t *const *rows, size_t x, const int16_t *w, size_t n) {
    int32_t a = 0;
    for (size_t k = 0; k < n; k++) a += (int32_t)rows[k][x] * w[k];
    a = (a + (1 << 19)) >> 20;
    return (uint8_t)(a < 0 ? 0 : a > 255 ? 255 : a);
}

#ifdef __ARM_NEON
/* Unaligned byte loads. The empty asm hides the load from the widening that follows: the LLVM
 * in zig 0.17 folds "unaligned load + vmovl" into an extending load that it lowers as two scalar
 * loads bounced through the stack. A plain unaligned vector load is a single vld1.8 (any
 * alignment), and the asm itself emits no instruction. */
static inline uint8x8_t ld8(const uint8_t *p) {
    uint8x8_t r;
    memcpy(&r, p, sizeof r);
    __asm__("" : "+w"(r));
    return r;
}
static inline uint8x16_t ld16(const uint8_t *p) {
    uint8x16_t r;
    memcpy(&r, p, sizeof r);
    __asm__("" : "+w"(r));
    return r;
}

/* Weights k and k+1 in lanes 0 and 1 (lanes 2 and 3 copy them), reading only those two: for the
 * 6-wide window the last output's weights end there. */
static inline int16x4_t ld_w2(const int16_t *w) {
    int32_t two;
    memcpy(&two, w, sizeof two);
    return vreinterpret_s16_s32(vdup_n_s32(two));
}

/* Products of one output's window: lanes sum to the dot product. */
static inline int32x4_t prod4(const uint8_t *p, const int16_t *w) { /* reads 8 bytes */
    int16x4_t v = vget_low_s16(vreinterpretq_s16_u16(vmovl_u8(ld8(p))));
    return vmull_s16(v, vld1_s16(w));
}
static inline int32x4_t prod8(const uint8_t *p, const int16_t *w) {
    int16x8_t v = vreinterpretq_s16_u16(vmovl_u8(ld8(p)));
    int16x8_t ww = vld1q_s16(w);
    return vmlal_s16(vmull_s16(vget_low_s16(v), vget_low_s16(ww)), vget_high_s16(v), vget_high_s16(ww));
}
static inline int32x4_t prod16(const uint8_t *p, const int16_t *w) {
    uint8x16_t b = ld16(p);
    int16x8_t v0 = vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(b)));
    int16x8_t v1 = vreinterpretq_s16_u16(vmovl_u8(vget_high_u8(b)));
    int16x8_t w0 = vld1q_s16(w), w1 = vld1q_s16(w + 8);
    int32x4_t a = vmull_s16(vget_low_s16(v0), vget_low_s16(w0));
    a = vmlal_s16(a, vget_high_s16(v0), vget_high_s16(w0));
    a = vmlal_s16(a, vget_low_s16(v1), vget_low_s16(w1));
    return vmlal_s16(a, vget_high_s16(v1), vget_high_s16(w1));
}
static inline int32x2_t hsum2(int32x4_t a, int32x4_t b) {
    return vpadd_s32(vpadd_s32(vget_low_s32(a), vget_high_s32(a)), vpadd_s32(vget_low_s32(b), vget_high_s32(b)));
}
/* 4 window products -> 4 rounded intermediates (clamped at 0 and 65535; caller clamps high). */
static inline uint16x4_t h_finish(int32x4_t p0, int32x4_t p1, int32x4_t p2, int32x4_t p3) {
    return vqmovun_s32(vrshrq_n_s32(vcombine_s32(hsum2(p0, p1), hsum2(p2, p3)), 8));
}

/* 8 outputs per iteration while every window (READ bytes from its start) lies inside the row.
 * Starts are non-decreasing, so once one block fails every later one does: scalar tail. */
#define H_ROW(N, PROD, READ)                                                                        \
    static size_t h_row##N(const uint8_t *row, size_t sw, const uint32_t *st, const int16_t *w,     \
                           size_t dw, uint16_t *out) {                                              \
        const uint16x8_t hi = vdupq_n_u16(MID_MAX);                                                 \
        size_t x = 0;                                                                               \
        for (; x + 8 <= dw && st[x + 7] + (READ) <= sw; x += 8) {                                   \
            const int16_t *wx = w + x * (N);                                                        \
            int32x4_t p0 = PROD(row + st[x + 0], wx + 0 * (N));                                     \
            int32x4_t p1 = PROD(row + st[x + 1], wx + 1 * (N));                                     \
            int32x4_t p2 = PROD(row + st[x + 2], wx + 2 * (N));                                     \
            int32x4_t p3 = PROD(row + st[x + 3], wx + 3 * (N));                                     \
            int32x4_t p4 = PROD(row + st[x + 4], wx + 4 * (N));                                     \
            int32x4_t p5 = PROD(row + st[x + 5], wx + 5 * (N));                                     \
            int32x4_t p6 = PROD(row + st[x + 6], wx + 6 * (N));                                     \
            int32x4_t p7 = PROD(row + st[x + 7], wx + 7 * (N));                                     \
            uint16x8_t r = vcombine_u16(h_finish(p0, p1, p2, p3), h_finish(p4, p5, p6, p7));        \
            vst1q_u16(out + x, vminq_u16(r, hi));                                                   \
        }                                                                                           \
        return x;                                                                                   \
    }
H_ROW(4, prod4, 8)
H_ROW(8, prod8, 8)
H_ROW(16, prod16, 16)

/* Vertical: 16 outputs per iteration in 4 independent accumulators; taps fully unrolled with the
 * row's weights held in registers (vmlal by lane), so the loop body is just loads and MACs. */
#define V_TAP(K, WV, L)                                                                             \
    do {                                                                                            \
        int16x8_t u0 = vreinterpretq_s16_u16(vld1q_u16(rows[K] + x));                               \
        int16x8_t u1 = vreinterpretq_s16_u16(vld1q_u16(rows[K] + x + 8));                           \
        a0 = vmlal_lane_s16(a0, vget_low_s16(u0), WV, L);                                           \
        a1 = vmlal_lane_s16(a1, vget_high_s16(u0), WV, L);                                          \
        a2 = vmlal_lane_s16(a2, vget_low_s16(u1), WV, L);                                           \
        a3 = vmlal_lane_s16(a3, vget_high_s16(u1), WV, L);                                          \
    } while (0)
#define V_TAPS4(B, WV) V_TAP(B + 0, WV, 0); V_TAP(B + 1, WV, 1); V_TAP(B + 2, WV, 2); V_TAP(B + 3, WV, 3)
#define V_ROW(N, BODY)                                                                              \
    static size_t v_row##N(const uint16_t *const *rows, const int16_t *w, size_t dw, uint8_t *out) { \
        const int16x4_t w0 = vld1_s16(w);                                                           \
        const int16x4_t w1 = (N) == 6 ? ld_w2(w + 4) : (N) > 4 ? vld1_s16(w + 4) : w0;              \
        const int16x4_t w2 = (N) > 8 ? vld1_s16(w + 8) : w0;                                        \
        const int16x4_t w3 = (N) > 8 ? vld1_s16(w + 12) : w0;                                       \
        (void)w1; (void)w2; (void)w3;                                                               \
        size_t x = 0;                                                                               \
        for (; x + 16 <= dw; x += 16) {                                                             \
            int32x4_t a0 = vdupq_n_s32(0), a1 = a0, a2 = a0, a3 = a0;                               \
            BODY;                                                                                   \
            uint16x8_t r0 = vcombine_u16(vqmovun_s32(vrshrq_n_s32(a0, 20)), vqmovun_s32(vrshrq_n_s32(a1, 20))); \
            uint16x8_t r1 = vcombine_u16(vqmovun_s32(vrshrq_n_s32(a2, 20)), vqmovun_s32(vrshrq_n_s32(a3, 20))); \
            vst1q_u8(out + x, vcombine_u8(vqmovn_u16(r0), vqmovn_u16(r1)));                       \
        }                                                                                           \
        return x;                                                                                   \
    }
V_ROW(4, V_TAPS4(0, w0))
V_ROW(6, V_TAPS4(0, w0); V_TAP(4, w1, 0); V_TAP(5, w1, 1))
V_ROW(8, V_TAPS4(0, w0); V_TAPS4(4, w1))
V_ROW(16, V_TAPS4(0, w0); V_TAPS4(4, w1); V_TAPS4(8, w2); V_TAPS4(12, w3))
#endif

static void h_row(const uint8_t *row, size_t sw, const uint32_t *st, const int16_t *w, size_t n, size_t dw,
                  uint16_t *out) {
    size_t x = 0;
#ifdef __ARM_NEON
    if (n == 4) x = h_row4(row, sw, st, w, dw, out);
    else if (n == 8) x = h_row8(row, sw, st, w, dw, out);
    else if (n == 16) x = h_row16(row, sw, st, w, dw, out);
#else
    (void)sw;
#endif
    for (; x < dw; x++) out[x] = h_one(row, st[x], w + x * n, n);
}

#ifdef __ARM_NEON
/* ---- Horizontal pass over a band of 8 rows ------------------------------------------------
 * The 8 rows are transposed (8x8 byte blocks, vtrn) and widened into T: column c holds its 8 row
 * values as one uint16x8 at T + 8c. An output's window is then n consecutive vectors, and each
 * tap is one vmlal by lane for all 8 rows at once, instead of a gather + horizontal sum per row.
 * Eight finished outputs (one vector each, lanes = rows) are transposed back and stored as
 * 8-wide pieces of the 8 intermediate rows. Same integer sums as h_one, so bit-identical. */
static void band_transpose(const uint8_t *src, size_t stride, size_t sw, uint16_t *T) {
    size_t c = 0;
    for (; c + 8 <= sw; c += 8) {
        /* Eight interleaved row streams defeat the A53's prefetcher: without these hints the
         * transpose waits on DRAM (49 ms vs 14.5 ms for a 2700x3840 page; 128 B ahead was best of
         * 64..512). PLD never faults, so running past the end of a row is harmless. */
        if ((c & 63) == 0)
            for (size_t r = 0; r < 8; r++) __builtin_prefetch(src + r * stride + c + 128);
        uint8x8x2_t t01 = vtrn_u8(ld8(src + 0 * stride + c), ld8(src + 1 * stride + c));
        uint8x8x2_t t23 = vtrn_u8(ld8(src + 2 * stride + c), ld8(src + 3 * stride + c));
        uint8x8x2_t t45 = vtrn_u8(ld8(src + 4 * stride + c), ld8(src + 5 * stride + c));
        uint8x8x2_t t67 = vtrn_u8(ld8(src + 6 * stride + c), ld8(src + 7 * stride + c));
        uint16x4x2_t u02 = vtrn_u16(vreinterpret_u16_u8(t01.val[0]), vreinterpret_u16_u8(t23.val[0]));
        uint16x4x2_t u13 = vtrn_u16(vreinterpret_u16_u8(t01.val[1]), vreinterpret_u16_u8(t23.val[1]));
        uint16x4x2_t u46 = vtrn_u16(vreinterpret_u16_u8(t45.val[0]), vreinterpret_u16_u8(t67.val[0]));
        uint16x4x2_t u57 = vtrn_u16(vreinterpret_u16_u8(t45.val[1]), vreinterpret_u16_u8(t67.val[1]));
        uint32x2x2_t c04 = vtrn_u32(vreinterpret_u32_u16(u02.val[0]), vreinterpret_u32_u16(u46.val[0]));
        uint32x2x2_t c26 = vtrn_u32(vreinterpret_u32_u16(u02.val[1]), vreinterpret_u32_u16(u46.val[1]));
        uint32x2x2_t c15 = vtrn_u32(vreinterpret_u32_u16(u13.val[0]), vreinterpret_u32_u16(u57.val[0]));
        uint32x2x2_t c37 = vtrn_u32(vreinterpret_u32_u16(u13.val[1]), vreinterpret_u32_u16(u57.val[1]));
        uint16_t *t = T + c * 8;
        vst1q_u16(t + 0, vmovl_u8(vreinterpret_u8_u32(c04.val[0])));
        vst1q_u16(t + 8, vmovl_u8(vreinterpret_u8_u32(c15.val[0])));
        vst1q_u16(t + 16, vmovl_u8(vreinterpret_u8_u32(c26.val[0])));
        vst1q_u16(t + 24, vmovl_u8(vreinterpret_u8_u32(c37.val[0])));
        vst1q_u16(t + 32, vmovl_u8(vreinterpret_u8_u32(c04.val[1])));
        vst1q_u16(t + 40, vmovl_u8(vreinterpret_u8_u32(c15.val[1])));
        vst1q_u16(t + 48, vmovl_u8(vreinterpret_u8_u32(c26.val[1])));
        vst1q_u16(t + 56, vmovl_u8(vreinterpret_u8_u32(c37.val[1])));
    }
    for (; c < sw; c++)
        for (size_t r = 0; r < 8; r++) T[c * 8 + r] = src[r * stride + c];
}

#define B_TAP(K, WV, L)                                                                             \
    do {                                                                                            \
        int16x8_t col = vreinterpretq_s16_u16(vld1q_u16(p + 8 * (K)));                              \
        lo = vmlal_lane_s16(lo, vget_low_s16(col), WV, L);                                          \
        hi = vmlal_lane_s16(hi, vget_high_s16(col), WV, L);                                         \
    } while (0)
#define B_TAPS4(B, WV) B_TAP(B + 0, WV, 0); B_TAP(B + 1, WV, 1); B_TAP(B + 2, WV, 2); B_TAP(B + 3, WV, 3)
/* One output for all 8 rows: lanes = rows, already rounded and clamped like h_one. */
#define B_OUT(N, BODY)                                                                              \
    static inline uint16x8_t band_out##N(const uint16_t *T, uint32_t s, const int16_t *w) {         \
        const uint16_t *p = T + (size_t)s * 8;                                                      \
        const int16x4_t w0 = vld1_s16(w);                                                           \
        const int16x4_t w1 = (N) == 6 ? ld_w2(w + 4) : (N) > 4 ? vld1_s16(w + 4) : w0;              \
        const int16x4_t w2 = (N) > 8 ? vld1_s16(w + 8) : w0;                                        \
        const int16x4_t w3 = (N) > 8 ? vld1_s16(w + 12) : w0;                                       \
        (void)w1; (void)w2; (void)w3;                                                               \
        int32x4_t lo = vdupq_n_s32(0), hi = lo;                                                     \
        BODY;                                                                                       \
        uint16x8_t r = vcombine_u16(vqmovun_s32(vrshrq_n_s32(lo, 8)), vqmovun_s32(vrshrq_n_s32(hi, 8))); \
        return vminq_u16(r, vdupq_n_u16(MID_MAX));                                                  \
    }
B_OUT(4, B_TAPS4(0, w0))
B_OUT(6, B_TAPS4(0, w0); B_TAP(4, w1, 0); B_TAP(5, w1, 1))
B_OUT(8, B_TAPS4(0, w0); B_TAPS4(4, w1))
B_OUT(16, B_TAPS4(0, w0); B_TAPS4(4, w1); B_TAPS4(8, w2); B_TAPS4(12, w3))

/* Transpose 8 output vectors (lanes = rows) into 8 row pieces and store them at x. */
static inline void band_store8(uint16x8_t o0, uint16x8_t o1, uint16x8_t o2, uint16x8_t o3, uint16x8_t o4,
                               uint16x8_t o5, uint16x8_t o6, uint16x8_t o7, uint16_t *const *orow, size_t x) {
    uint16x8x2_t a01 = vtrnq_u16(o0, o1), a23 = vtrnq_u16(o2, o3), a45 = vtrnq_u16(o4, o5), a67 = vtrnq_u16(o6, o7);
    uint32x4x2_t b02 = vtrnq_u32(vreinterpretq_u32_u16(a01.val[0]), vreinterpretq_u32_u16(a23.val[0]));
    uint32x4x2_t b13 = vtrnq_u32(vreinterpretq_u32_u16(a01.val[1]), vreinterpretq_u32_u16(a23.val[1]));
    uint32x4x2_t b46 = vtrnq_u32(vreinterpretq_u32_u16(a45.val[0]), vreinterpretq_u32_u16(a67.val[0]));
    uint32x4x2_t b57 = vtrnq_u32(vreinterpretq_u32_u16(a45.val[1]), vreinterpretq_u32_u16(a67.val[1]));
    vst1q_u16(orow[0] + x, vreinterpretq_u16_u32(vcombine_u32(vget_low_u32(b02.val[0]), vget_low_u32(b46.val[0]))));
    vst1q_u16(orow[1] + x, vreinterpretq_u16_u32(vcombine_u32(vget_low_u32(b13.val[0]), vget_low_u32(b57.val[0]))));
    vst1q_u16(orow[2] + x, vreinterpretq_u16_u32(vcombine_u32(vget_low_u32(b02.val[1]), vget_low_u32(b46.val[1]))));
    vst1q_u16(orow[3] + x, vreinterpretq_u16_u32(vcombine_u32(vget_low_u32(b13.val[1]), vget_low_u32(b57.val[1]))));
    vst1q_u16(orow[4] + x, vreinterpretq_u16_u32(vcombine_u32(vget_high_u32(b02.val[0]), vget_high_u32(b46.val[0]))));
    vst1q_u16(orow[5] + x, vreinterpretq_u16_u32(vcombine_u32(vget_high_u32(b13.val[0]), vget_high_u32(b57.val[0]))));
    vst1q_u16(orow[6] + x, vreinterpretq_u16_u32(vcombine_u32(vget_high_u32(b02.val[1]), vget_high_u32(b46.val[1]))));
    vst1q_u16(orow[7] + x, vreinterpretq_u16_u32(vcombine_u32(vget_high_u32(b13.val[1]), vget_high_u32(b57.val[1]))));
}

#define H_BAND(N)                                                                                   \
    static void h_band##N(const uint16_t *T, const uint32_t *xs, const int16_t *w, size_t dw,       \
                          uint16_t *const *orow) {                                                  \
        size_t x = 0;                                                                               \
        for (; x + 8 <= dw; x += 8) {                                                               \
            const int16_t *wx = w + x * (N);                                                        \
            band_store8(band_out##N(T, xs[x + 0], wx + 0 * (N)), band_out##N(T, xs[x + 1], wx + 1 * (N)), \
                        band_out##N(T, xs[x + 2], wx + 2 * (N)), band_out##N(T, xs[x + 3], wx + 3 * (N)), \
                        band_out##N(T, xs[x + 4], wx + 4 * (N)), band_out##N(T, xs[x + 5], wx + 5 * (N)), \
                        band_out##N(T, xs[x + 6], wx + 6 * (N)), band_out##N(T, xs[x + 7], wx + 7 * (N)), \
                        orow, x);                                                                   \
        }                                                                                           \
        for (; x < dw; x++) {                                                                       \
            uint16_t v[8];                                                                          \
            vst1q_u16(v, band_out##N(T, xs[x], w + x * (N)));                                       \
            for (size_t r = 0; r < 8; r++) orow[r][x] = v[r];                                       \
        }                                                                                           \
    }
H_BAND(4)
H_BAND(6)
H_BAND(8)
H_BAND(16)
#endif

/* Horizontal pass for 8 consecutive source rows (src points at the first) into orow[0..8]. */
static void h_band(const uint8_t *src, size_t stride, size_t sw, const uint32_t *xs, const int16_t *xw, size_t n,
                   size_t dw, uint16_t *const *orow, uint16_t *T) {
#ifdef __ARM_NEON
    if (n == 4 || n == 6 || n == 8 || n == 16) {
        band_transpose(src, stride, sw, T);
        if (n == 4) h_band4(T, xs, xw, dw, orow);
        else if (n == 6) h_band6(T, xs, xw, dw, orow);
        else if (n == 8) h_band8(T, xs, xw, dw, orow);
        else h_band16(T, xs, xw, dw, orow);
        return;
    }
#else
    (void)T;
#endif
    for (size_t r = 0; r < 8; r++) h_row(src + r * stride, sw, xs, xw, n, dw, orow[r]);
}

static void v_row(const uint16_t *const *rows, const int16_t *w, size_t n, size_t dw, uint8_t *out) {
    size_t x = 0;
#ifdef __ARM_NEON
    if (n == 4) x = v_row4(rows, w, dw, out);
    else if (n == 6) x = v_row6(rows, w, dw, out);
    else if (n == 8) x = v_row8(rows, w, dw, out);
    else if (n == 16) x = v_row16(rows, w, dw, out);
#endif
    for (; x < dw; x++) out[x] = v_one(rows, x, w, n);
}

#define RING 32 /* intermediate rows kept; >= 16 taps + 8-row band + 7 rows of band overshoot */

/* Resample an sw x sh window (rows `stride` bytes apart) to dw x dh, streaming: source rows are
 * filtered horizontally once each (8-row bands where possible) into a ring of RING intermediate
 * rows (ring: RING * dw u16), and each output row is the vertical sum over its ny ring rows.
 * T is band scratch (8 * sw u16). Caller guarantees: 1 <= nx, ny <= 16; every xs[x] + nx <= sw;
 * every ys[y] + ny <= sh; ys non-decreasing; weight arrays hold dw * nx and dh * ny entries. */
void kpw6_resample(const uint8_t *src, size_t stride, size_t sw, size_t sh, const uint32_t *xs, const int16_t *xw,
                   size_t nx, size_t dw, const uint32_t *ys, const int16_t *yw, size_t ny, size_t dh, uint16_t *ring,
                   uint16_t *T, uint8_t *out) {
    const uint16_t *rows[16];
    size_t next = 0; /* rows < next are filtered (the last RING of them are still in the ring) */
    for (size_t y = 0; y < dh; y++) {
        size_t s = ys[y];
        if (next < (s & ~(size_t)7)) next = s & ~(size_t)7; /* skip rows no window needs; keep 8-alignment */
        while (next < s + ny) {
            if ((next & 7) == 0 && next + 8 <= sh) {
                uint16_t *orow[8];
                for (size_t r = 0; r < 8; r++) orow[r] = ring + ((next + r) % RING) * dw;
                h_band(src + next * stride, stride, sw, xs, xw, nx, dw, orow, T);
                next += 8;
            } else {
                h_row(src + next * stride, sw, xs, xw, nx, dw, ring + (next % RING) * dw);
                next++;
            }
        }
        /* next <= s + ny + 7 and RING >= ny + 16 > ny + 7, so rows s..s+ny-1 are all still in the ring. */
        for (size_t k = 0; k < ny; k++) rows[k] = ring + ((s + k) % RING) * dw;
        v_row(rows, yw + y * ny, ny, dw, out + y * dw);
    }
}

/* Ring rows the caller must allocate (times dw). */
size_t kpw6_ring_rows(void) { return RING; }

/* CRC-32 (IEEE, as in ZIP) of p[0..n], continuing from `crc` (0 to start). The A53's crc32
 * instructions do 4 bytes per instruction; the bitwise fallback is only for host builds. */
uint32_t kpw6_crc32(uint32_t crc, const uint8_t *p, size_t n) {
    crc = ~crc;
#ifdef __ARM_FEATURE_CRC32
    for (; n && ((uintptr_t)p & 3); n--) crc = __crc32b(crc, *p++);
    for (; n >= 16; n -= 16, p += 16) {
        uint32_t w[4];
        memcpy(w, p, 16);
        crc = __crc32w(crc, w[0]);
        crc = __crc32w(crc, w[1]);
        crc = __crc32w(crc, w[2]);
        crc = __crc32w(crc, w[3]);
    }
    for (; n; n--) crc = __crc32b(crc, *p++);
#else
    for (; n; n--) {
        crc ^= *p++;
        for (int k = 0; k < 8; k++) crc = (crc >> 1) ^ (0xEDB88320u & -(crc & 1));
    }
#endif
    return ~crc;
}

/* 1 when the NEON paths were compiled in (reported by `kpw6 selftest`). */
int kpw6_simd_neon(void) {
#ifdef __ARM_NEON
    return 1;
#else
    return 0;
#endif
}
