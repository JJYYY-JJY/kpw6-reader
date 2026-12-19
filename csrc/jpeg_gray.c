/*
 * jpeg_gray.c: libjpeg-turbo -> 8-bit grayscale, for src/img/decode.rs.
 *
 * libjpeg reports fatal errors through error_exit(), whose default calls exit(). Here it
 * longjmp()s back into the kj_* function that called the library, and every kj_* function
 * returns a status instead. Rust only ever calls kj_* functions and is never between a setjmp()
 * and its longjmp(), so an error can neither unwind nor skip Rust frames.
 *
 * Usage: kj_new -> kj_read_header -> (caller checks the size) -> kj_start (picks the output
 * color space and the DCT scale) -> (caller allocates output_width * output_height bytes) ->
 * kj_decode_rows -> kj_free. After any failure, only kj_message and kj_free may be called.
 *
 * Two-core decoding: a baseline (single-scan) file can be decoded as two independent
 * decompressors over the same data, one producing the top rows and the other the rest. The
 * second one has to entropy-decode the top part too (jpeg_skip_scanlines: Huffman only, no
 * coefficients, IDCT or output), but that is the cheaper half of the work, and its output is
 * bit-identical to a sequential decode. kj_split_rows says whether and on which row grid.
 *
 * Grayscale output: YCbCr and grayscale files decode only the Y component (libjpeg skips chroma
 * IDCT and upsampling), RGB files go through libjpeg's RGB->Y conversion. Lossless files cannot
 * be color-converted by libjpeg, and libjpeg has no CMYK->gray conversion, so those decode in
 * their own color space and are converted here. 12-bit lossy and 9..16-bit lossless files use the
 * jpeg12_/jpeg16_ APIs and are scaled down to 8 bits.
 */

#include <setjmp.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

/* For master->lossless; the library is vendored at a fixed version, so the private struct
 * layout is the one we were compiled with. */
#define JPEG_INTERNALS
#include "jpeglib.h"
#include "jerror.h"

/* Progressive files can have any number of scans, and every scan makes libjpeg walk the whole
 * coefficient buffer, so a small hostile file can take minutes. libjpeg.txt recommends a limit;
 * real encoders emit about 10. */
#define KJ_MAX_SCANS  500
/* The work is scans x blocks, so a big frame also gets a budget in block-scans: 32M is about
 * 0.15 s on the host and allows 16 scans of a 40 Mpx 4:4:4 page (2M blocks), and about 64 of a
 * 10 Mpx one; encoders write about 10. 480 scans of a 16384x2560 gray frame (655k blocks) took
 * 1.2 s. */
#define KJ_MAX_SCAN_BLOCKS  (32u << 20)

enum kj_mode {
  KJ_DIRECT,   /* one 8-bit gray component: rows go straight into the caller's buffer */
  KJ_FIRST,    /* first component is luma (gray, or Y of a lossless YCbCr file) */
  KJ_RGB,      /* lossless RGB */
  KJ_CMYK,     /* CMYK or YCCK (converted to CMYK by libjpeg) */
  KJ_YCC       /* lossy 8-bit YCbCr, chroma wanted: Y to the output, Cb/Cr to a half-size plane */
};

typedef struct {
  struct jpeg_error_mgr pub;
  jmp_buf jump;
  char msg[JMSG_LENGTH_MAX + 64];
} kj_error_mgr;

typedef struct kj_dec {
  struct jpeg_decompress_struct cinfo;
  kj_error_mgr err;
  struct jpeg_progress_mgr progress;
  int mode;
  int state;
  int short_data;
} kj_dec;

/* kj_* call order; after any failure the state stays KJ_FAILED. */
enum kj_state { KJ_NEW, KJ_HEADER, KJ_STARTED, KJ_DONE, KJ_FAILED };

/* Mirrored by turbo::Header in src/img/decode.rs. */
typedef struct {
  uint32_t width, height;
  int32_t components, color_space, precision;
  int32_t progressive, arith, lossless;
  /* Huffman symbols in the first scan's chroma DC / AC tables (the most over components 1..2),
   * or -1 if unknown (not a 3-component single-scan Huffman file). 1 and 1 means the encoder
   * saw no chroma at all (optimised tables of a gray image): skip decoding it. */
  int32_t chroma_dc_syms, chroma_ac_syms;
} kj_header;

static int huff_syms(const JHUFF_TBL *t)
{
  int i, n = 0;

  if (!t)
    return -1;
  for (i = 1; i <= 16; i++)
    n += t->bits[i];
  return n;
}

static void kj_error_exit(j_common_ptr cinfo)
{
  kj_error_mgr *err = (kj_error_mgr *)cinfo->err;

  (*cinfo->err->format_message) (cinfo, err->msg);
  longjmp(err->jump, 1);
}

/* Warnings (corrupt or truncated data: libjpeg fills in the rest of the image and goes on) are
 * counted in num_warnings but never printed. Two of them say the data stopped before the image
 * did: the file ran out (JWRN_JPEG_EOF) or a scan reached a marker while it still needed bits
 * (JWRN_HIT_MARKER). Whole files from any encoder never cause these (unlike "extraneous bytes
 * before marker", which padding or junk between segments in good files can), so kj_short_data
 * reports them: the rows past that point are gray fill. */
static void kj_emit_message(j_common_ptr cinfo, int msg_level)
{
  if (msg_level >= 0)
    return;
  if (cinfo->err->msg_code == JWRN_JPEG_EOF || cinfo->err->msg_code == JWRN_HIT_MARKER)
    ((kj_dec *)cinfo)->short_data = 1; /* cinfo is kj_dec's first member */
  cinfo->err->num_warnings++;
}

static void kj_progress(j_common_ptr cinfo)
{
  j_decompress_ptr d = (j_decompress_ptr)cinfo;
  kj_error_mgr *err = (kj_error_mgr *)cinfo->err;

  unsigned long long blocks = 0;
  int ci;

  if (d->input_scan_number > KJ_MAX_SCANS) {
    snprintf(err->msg, sizeof(err->msg), "more than %d scans", KJ_MAX_SCANS);
    longjmp(err->jump, 1);
  }
  if (d->input_scan_number <= 1 || !d->comp_info)
    return;
  for (ci = 0; ci < d->num_components; ci++)
    blocks += (unsigned long long)d->comp_info[ci].width_in_blocks * d->comp_info[ci].height_in_blocks;
  if (blocks * (unsigned long long)d->input_scan_number > KJ_MAX_SCAN_BLOCKS) {
    snprintf(err->msg, sizeof(err->msg), "%d scans of %llu blocks is too much work", d->input_scan_number,
             blocks);
    longjmp(err->jump, 1);
  }
}

kj_dec *kj_new(void)
{
  kj_dec *d = (kj_dec *)calloc(1, sizeof(kj_dec));

  if (!d)
    return NULL;
  d->cinfo.err = jpeg_std_error(&d->err.pub);
  d->err.pub.error_exit = kj_error_exit;
  d->err.pub.emit_message = kj_emit_message;
  return d;
}

void kj_free(kj_dec *d)
{
  if (!d)
    return;
  /* Safe on a never-created or half-created object: cinfo starts zeroed (mem == NULL). */
  jpeg_destroy_decompress(&d->cinfo);
  free(d);
}

const char *kj_message(const kj_dec *d)
{
  return d->err.msg;
}

/* Whether the data ran out before the rows decoded so far (see kj_emit_message). */
int kj_short_data(const kj_dec *d)
{
  return d->short_data;
}

/* Parse markers up to the first SOS. `data` must stay valid until kj_free. max_memory caps what
 * libjpeg may allocate for whole-image buffers (progressive files keep every coefficient). */
int kj_read_header(kj_dec *d, const unsigned char *data, size_t len, long max_memory,
                   kj_header *h)
{
  j_decompress_ptr cinfo = &d->cinfo;

  if (setjmp(d->err.jump))
    return -1;
  if (d->state != KJ_NEW) {
    snprintf(d->err.msg, sizeof(d->err.msg), "kj_read_header called out of order");
    return -1;
  }
  d->state = KJ_FAILED;
  jpeg_create_decompress(cinfo);
  cinfo->mem->max_memory_to_use = max_memory;
  d->progress.progress_monitor = kj_progress;
  cinfo->progress = &d->progress;
  jpeg_mem_src(cinfo, data, (unsigned long)len);
  jpeg_read_header(cinfo, TRUE);

  h->width = cinfo->image_width;
  h->height = cinfo->image_height;
  h->components = cinfo->num_components;
  h->color_space = cinfo->jpeg_color_space;
  h->precision = cinfo->data_precision;
  h->progressive = cinfo->progressive_mode;
  h->arith = cinfo->arith_code;
  h->lossless = cinfo->master->lossless;
  h->chroma_dc_syms = h->chroma_ac_syms = -1;
  if (cinfo->num_components == 3 && cinfo->comps_in_scan == 3 && !cinfo->progressive_mode &&
      !cinfo->arith_code && !h->lossless) {
    int ci;

    h->chroma_dc_syms = h->chroma_ac_syms = 0;
    for (ci = 1; ci < 3; ci++) {
      /* SOS table numbers are 4-bit fields that libjpeg only range-checks when the scan
       * starts: a damaged file can name table 15 here. */
      int dn = cinfo->comp_info[ci].dc_tbl_no, an = cinfo->comp_info[ci].ac_tbl_no;
      int dc = dn >= 0 && dn < NUM_HUFF_TBLS ? huff_syms(cinfo->dc_huff_tbl_ptrs[dn]) : -1;
      int ac = an >= 0 && an < NUM_HUFF_TBLS ? huff_syms(cinfo->ac_huff_tbl_ptrs[an]) : -1;

      if (dc < 0 || ac < 0) {
        h->chroma_dc_syms = h->chroma_ac_syms = -1;
        break;
      }
      if (dc > h->chroma_dc_syms)
        h->chroma_dc_syms = dc;
      if (ac > h->chroma_ac_syms)
        h->chroma_ac_syms = ac;
    }
  }
  d->state = KJ_HEADER;
  return 0;
}

/* Choose the output color space and decode at scale_num/8 (1..8; ignored for lossless files),
 * and report the resulting output size. With want_chroma, a lossy 8-bit YCbCr file also yields
 * its chroma (see kj_decode_rows) and *has_chroma is set. */
int kj_start(kj_dec *d, unsigned int scale_num, int want_chroma, uint32_t *out_w, uint32_t *out_h,
             int *has_chroma)
{
  j_decompress_ptr cinfo = &d->cinfo;
  boolean lossless;

  if (setjmp(d->err.jump))
    return -1;
  if (d->state != KJ_HEADER) {
    snprintf(d->err.msg, sizeof(d->err.msg), "kj_start called out of order");
    return -1;
  }
  d->state = KJ_FAILED;
  lossless = cinfo->master->lossless;
  switch (cinfo->jpeg_color_space) {
  case JCS_GRAYSCALE:
    cinfo->out_color_space = JCS_GRAYSCALE;
    d->mode = KJ_FIRST;
    break;
  case JCS_YCbCr:
    if (want_chroma && !lossless && cinfo->data_precision == 8 && cinfo->num_components == 3) {
      /* No colour conversion; chroma is only point-sampled at half size, so plain replication
       * is all the upsampling it needs. */
      cinfo->out_color_space = JCS_YCbCr;
      cinfo->do_fancy_upsampling = FALSE;
      d->mode = KJ_YCC;
      break;
    }
    cinfo->out_color_space = lossless ? JCS_YCbCr : JCS_GRAYSCALE;
    d->mode = KJ_FIRST;
    break;
  case JCS_RGB:
    cinfo->out_color_space = lossless ? JCS_RGB : JCS_GRAYSCALE;
    d->mode = lossless ? KJ_RGB : KJ_FIRST;
    break;
  case JCS_CMYK:
  case JCS_YCCK:
    /* YCCK->CMYK is a color conversion, which libjpeg refuses (with an error) if lossless. */
    cinfo->out_color_space = JCS_CMYK;
    d->mode = KJ_CMYK;
    break;
  default:
    snprintf(d->err.msg, sizeof(d->err.msg), "unsupported JPEG color space %d with %d components",
             (int)cinfo->jpeg_color_space, cinfo->num_components);
    return -1;
  }
  if (d->mode == KJ_FIRST && cinfo->out_color_space == JCS_GRAYSCALE &&
      cinfo->data_precision == 8)
    d->mode = KJ_DIRECT;
  cinfo->dct_method = JDCT_ISLOW;
  if (!lossless && scale_num >= 1 && scale_num < 8) {
    cinfo->scale_num = scale_num;
    cinfo->scale_denom = 8;
  }
  jpeg_calc_output_dimensions(cinfo);
  *out_w = cinfo->output_width;
  *out_h = cinfo->output_height;
  *has_chroma = d->mode == KJ_YCC;
  d->state = KJ_STARTED;
  return 0;
}

static unsigned char luma(unsigned int r, unsigned int g, unsigned int b)
{
  /* 0.299, 0.587, 0.114 in 16-bit fixed point (sum 65536), as libjpeg's rgb_gray_convert. */
  return (unsigned char)((19595 * r + 38470 * g + 7471 * b + 32768) >> 16);
}

/* Convert one row of `n` pixels with `nc` components each, already scaled to 0..255. */
static void to_gray(const kj_dec *d, const unsigned char *in, int nc, JDIMENSION n,
                    unsigned char *out)
{
  JDIMENSION x;

  switch (d->mode) {
  case KJ_RGB:
    for (x = 0; x < n; x++, in += nc)
      out[x] = luma(in[0], in[1], in[2]);
    break;
  case KJ_CMYK:
    /* Adobe (Photoshop) CMYK JPEGs store inverted values: 255 = no ink. */
    for (x = 0; x < n; x++, in += nc) {
      unsigned int c = in[0], m = in[1], y = in[2], k = in[3];

      if (!d->cinfo.saw_Adobe_marker) {
        c = 255 - c;  m = 255 - m;  y = 255 - y;  k = 255 - k;
      }
      out[x] = luma((c * k + 127) / 255, (m * k + 127) / 255, (y * k + 127) / 255);
    }
    break;
  default:
    for (x = 0; x < n; x++, in += nc)
      out[x] = in[0];
  }
}

static unsigned char scale8(unsigned int v, unsigned int maxval)
{
  return (unsigned char)(((v > maxval ? maxval : v) * 255u + maxval / 2) / maxval);
}

static int split_rows(kj_dec *d)
{
  j_decompress_ptr cinfo = &d->cinfo;

  if (d->state != KJ_STARTED || (d->mode != KJ_DIRECT && d->mode != KJ_YCC) || cinfo->master->lossless ||
      jpeg_has_multiple_scans(cinfo))
    return 0;
  return cinfo->min_DCT_scaled_size * cinfo->max_v_samp_factor;
}

/* After kj_start: the row multiple at which kj_decode_rows may start (one iMCU row), or 0 if
 * this file cannot start anywhere but the top cheaply. Skipping is only cheap for a single
 * interleaved scan; multi-scan files are entirely entropy-decoded by jpeg_start_decompress. */
int kj_split_rows(kj_dec *d)
{
  /* jpeg_has_multiple_scans() cannot fail in DSTATE_READY, but every entry point that calls the
   * library must own the jump target, or a longjmp would land in a dead frame. */
  if (setjmp(d->err.jump))
    return 0;
  return split_rows(d);
}

/* Decode output rows [y0, y1) into `out` (row y at out + (y - y0) * output_width; out_len must
 * hold them all). y0 > 0 requires y0 to be a multiple of kj_split_rows(). In KJ_YCC mode the
 * chroma of every even row and column goes to `chroma` as Cb,Cr pairs: row y/2 at
 * chroma + (y - y0) / 2 * cw * 2 with cw = (output_width + 1) / 2 (unused otherwise). */
int kj_decode_rows(kj_dec *d, unsigned char *out, size_t out_len, unsigned char *chroma,
                   size_t chroma_len, uint32_t y0, uint32_t y1)
{
  j_decompress_ptr cinfo = &d->cinfo;
  JDIMENSION w, h, y, got;
  int nc, prec;
  unsigned int maxval;
  size_t i, n;
  JSAMPARRAY tmp = NULL;
  unsigned char *row8 = NULL;

  if (setjmp(d->err.jump))
    return -1;
  if (d->state != KJ_STARTED) {
    snprintf(d->err.msg, sizeof(d->err.msg), "kj_decode_rows called out of order");
    return -1;
  }
  if (y0 > 0) {
    int unit = split_rows(d);

    if (unit == 0 || y0 % unit != 0) {
      snprintf(d->err.msg, sizeof(d->err.msg), "cannot start decoding at row %u", (unsigned)y0);
      return -1;
    }
  }
  d->state = KJ_FAILED;
  jpeg_start_decompress(cinfo);
  w = cinfo->output_width;
  h = cinfo->output_height;
  nc = cinfo->out_color_components;
  prec = cinfo->data_precision;
  maxval = (1u << prec) - 1;
  n = (size_t)w * nc;
  if (y0 > y1 || y1 > h || (size_t)w * (y1 - y0) > out_len ||
      (d->mode == KJ_YCC && ((y0 & 1) || (size_t)(w + 1) / 2 * 2 * ((y1 - y0 + 1) / 2) > chroma_len))) {
    snprintf(d->err.msg, sizeof(d->err.msg), "rows %u..%u of %ux%u do not fit the buffer",
             (unsigned)y0, (unsigned)y1, (unsigned)w, (unsigned)h);
    return -1;
  }
  if (y0 > 0 && jpeg_skip_scanlines(cinfo, y0) != y0) {
    snprintf(d->err.msg, sizeof(d->err.msg), "could not skip to row %u", (unsigned)y0);
    return -1;
  }
  if (d->mode == KJ_YCC) {
    /* 8-bit only (see kj_start): rows are read 16 at a time and used in place. */
    tmp = (*cinfo->mem->alloc_sarray) ((j_common_ptr)cinfo, JPOOL_IMAGE, (JDIMENSION)n, 16);
  } else if (d->mode != KJ_DIRECT) {
    /* alloc_sarray sizes samples by data_precision (2 bytes above 8 bits). */
    tmp = (*cinfo->mem->alloc_sarray) ((j_common_ptr)cinfo, JPOOL_IMAGE, (JDIMENSION)n, 1);
    row8 = (unsigned char *)(*cinfo->mem->alloc_large) ((j_common_ptr)cinfo, JPOOL_IMAGE, n);
  }
  while ((y = cinfo->output_scanline) < y1) {
    if (d->mode == KJ_DIRECT) {
      JSAMPROW rows[16];
      JDIMENSION k, want = y1 - y < 16 ? y1 - y : 16;

      for (k = 0; k < want; k++)
        rows[k] = out + (size_t)(y - y0 + k) * w;
      got = jpeg_read_scanlines(cinfo, rows, want);
    } else if (d->mode == KJ_YCC) {
      JDIMENSION k, x, want = y1 - y < 16 ? y1 - y : 16;

      got = jpeg_read_scanlines(cinfo, tmp, want);
      for (k = 0; k < got; k++) {
        const unsigned char *in = tmp[k];
        unsigned char *o = out + (size_t)(y + k - y0) * w;

        for (x = 0; x < w; x++)
          o[x] = in[3 * x];
        if (!((y + k - y0) & 1)) {
          unsigned char *c = chroma + (size_t)(y + k - y0) / 2 * ((w + 1) / 2) * 2;

          for (x = 0; x < w; x += 2, c += 2) {
            c[0] = in[3 * x + 1];
            c[1] = in[3 * x + 2];
          }
        }
      }
    } else if (prec <= 8) {
      got = jpeg_read_scanlines(cinfo, tmp, 1);
      for (i = 0; got && i < n; i++)
        row8[i] = prec == 8 ? tmp[0][i] : scale8(tmp[0][i], maxval);
    } else if (prec <= 12) {
      J12SAMPROW s = ((J12SAMPARRAY)tmp)[0];

      got = jpeg12_read_scanlines(cinfo, (J12SAMPARRAY)tmp, 1);
      for (i = 0; got && i < n; i++)
        row8[i] = scale8(s[i] < 0 ? 0 : (unsigned int)s[i], maxval);
    } else {
      J16SAMPROW s = ((J16SAMPARRAY)tmp)[0];

      got = jpeg16_read_scanlines(cinfo, (J16SAMPARRAY)tmp, 1);
      for (i = 0; got && i < n; i++)
        row8[i] = scale8(s[i], maxval);
    }
    /* The memory source never suspends, so no progress would mean an endless loop. */
    if (got == 0) {
      snprintf(d->err.msg, sizeof(d->err.msg), "decoder stalled at row %u", (unsigned)y);
      return -1;
    }
    if (d->mode != KJ_DIRECT && d->mode != KJ_YCC)
      to_gray(d, row8, nc, w, out + (size_t)(y - y0) * w);
  }
  /* jpeg_finish_decompress() is skipped on purpose: every row is in `out` already, and it would
   * only read on to EOI, where trailing garbage could turn a good page into an error (and the
   * top half of a split decode stops early anyway). */
  d->state = KJ_DONE;
  return 0;
}
