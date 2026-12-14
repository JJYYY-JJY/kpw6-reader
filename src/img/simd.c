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
        const int16x4_t w1 = (N) > 4 ? vld1_s16(w + 4) : w0;                                        \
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

static void v_row(const uint16_t *const *rows, const int16_t *w, size_t n, size_t dw, uint8_t *out) {
    size_t x = 0;
#ifdef __ARM_NEON
    if (n == 4) x = v_row4(rows, w, dw, out);
    else if (n == 8) x = v_row8(rows, w, dw, out);
    else if (n == 16) x = v_row16(rows, w, dw, out);
#endif
    for (; x < dw; x++) out[x] = v_one(rows, x, w, n);
}

/* Resample an sw x sh window (rows `stride` bytes apart) to dw x dh, streaming: each source row is
 * filtered horizontally once, into a ring of ny intermediate rows (ring: ny * dw u16), and each
 * output row is the vertical sum over the ring. Caller guarantees: 1 <= nx, ny <= 16; every
 * xs[x] + nx <= sw; every ys[y] + ny <= sh; ys non-decreasing; weight arrays hold dw * nx and
 * dh * ny entries. */
void kpw6_resample(const uint8_t *src, size_t stride, size_t sw, size_t sh, const uint32_t *xs, const int16_t *xw,
                   size_t nx, size_t dw, const uint32_t *ys, const int16_t *yw, size_t ny, size_t dh, uint16_t *ring,
                   uint8_t *out) {
    const uint16_t *rows[16];
    size_t next = 0; /* next source row to filter horizontally */
    (void)sh;
    for (size_t y = 0; y < dh; y++) {
        size_t s = ys[y];
        if (next < s) next = s; /* rows above the window are never needed again */
        for (; next < s + ny; next++) h_row(src + next * stride, sw, xs, xw, nx, dw, ring + (next % ny) * dw);
        for (size_t k = 0; k < ny; k++) rows[k] = ring + ((s + k) % ny) * dw;
        v_row(rows, yw + y * ny, ny, dw, out + y * dw);
    }
}

/* 1 when the NEON paths were compiled in (reported by `kpw6 selftest`). */
int kpw6_simd_neon(void) {
#ifdef __ARM_NEON
    return 1;
#else
    return 0;
#endif
}
