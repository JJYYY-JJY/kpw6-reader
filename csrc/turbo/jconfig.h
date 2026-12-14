/* Hand-written equivalent of libjpeg-turbo 3.2.1 src/jconfig.h.in as CMake would generate it for
 * this project (no CMake at build time; see build.rs). Decoder only, 8/12/16-bit, arithmetic
 * decoding on, libjpeg v6b API. KPW6_JPEG_NEON is set by build.rs for 32-bit Arm targets. */

#define JPEG_LIB_VERSION  62

#define LIBJPEG_TURBO_VERSION  3.2.1

#define LIBJPEG_TURBO_VERSION_NUMBER  3002001

/* #undef C_ARITH_CODING_SUPPORTED */

#define D_ARITH_CODING_SUPPORTED 1

#define MEM_SRCDST_SUPPORTED  1

#ifdef KPW6_JPEG_NEON
#define WITH_SIMD 1
#endif

#ifndef BITS_IN_JSAMPLE
#define BITS_IN_JSAMPLE  8
#endif

/* #undef RIGHT_SHIFT_IS_UNSIGNED */
