/* Hand-written equivalent of libjpeg-turbo 3.2.1 src/jconfigint.h.in for a GCC/Clang build
 * (zig cc for armv7-unknown-linux-musleabihf, or the host compiler for tests). */

#define BUILD  "kpw6"

#define HIDDEN  __attribute__((visibility("hidden")))

#undef inline

#define INLINE  __inline__ __attribute__((always_inline))

#define THREAD_LOCAL  __thread

#define PACKAGE_NAME  "libjpeg-turbo"

#define VERSION  "3.2.1"

#if defined(__SIZEOF_SIZE_T__) && __SIZEOF_SIZE_T__ == 8
#define SIZEOF_SIZE_T  8
#else
#define SIZEOF_SIZE_T  4
#endif

/* __builtin_ctzl() exists in GCC/Clang, and unsigned long has the size of size_t on both
 * ILP32 (armv7) and LP64 (x86_64 Linux) targets. */
#define HAVE_BUILTIN_CTZL

/* #undef HAVE_INTRIN_H */

#if defined(__has_attribute)
#if __has_attribute(fallthrough)
#define FALLTHROUGH  __attribute__((fallthrough));
#else
#define FALLTHROUGH
#endif
#else
#define FALLTHROUGH
#endif

#ifndef BITS_IN_JSAMPLE
#define BITS_IN_JSAMPLE  8
#endif

#undef C_ARITH_CODING_SUPPORTED
#undef D_ARITH_CODING_SUPPORTED
#undef WITH_SIMD

#if BITS_IN_JSAMPLE == 8

/* #undef C_ARITH_CODING_SUPPORTED */

#define D_ARITH_CODING_SUPPORTED 1

#ifdef KPW6_JPEG_NEON
#define WITH_SIMD 1
#define SIMD_ARCHITECTURE  ARM
#endif

/* #undef WITH_SIMDE */

#endif

/* #undef WITH_PROFILE */
