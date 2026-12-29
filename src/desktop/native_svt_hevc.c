// Direct Intel SVT-HEVC encoder via dlopen("libSvtHevcEnc.so.1").
// Zero link-time dependency on libSvtHevcEnc. Note: SVT-HEVC allocates ~2.3-3.3 GB
// RSS and ~96 worker threads per instance; opt-in only with explicit user warnings.
#define _GNU_SOURCE
#include <EbApi.h>
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef EB_ERRORTYPE (*fn_init_handle)(EB_COMPONENTTYPE **, void *, EB_H265_ENC_CONFIGURATION *);
typedef EB_ERRORTYPE (*fn_set_param)(EB_COMPONENTTYPE *, EB_H265_ENC_CONFIGURATION *);
typedef EB_ERRORTYPE (*fn_init_enc)(EB_COMPONENTTYPE *);
typedef EB_ERRORTYPE (*fn_send_pic)(EB_COMPONENTTYPE *, EB_BUFFERHEADERTYPE *);
typedef EB_ERRORTYPE (*fn_get_pkt)(EB_COMPONENTTYPE *, EB_BUFFERHEADERTYPE **, uint8_t);
typedef void (*fn_rel_out)(EB_BUFFERHEADERTYPE **);
typedef EB_ERRORTYPE (*fn_deinit_enc)(EB_COMPONENTTYPE *);
typedef EB_ERRORTYPE (*fn_deinit_handle)(EB_COMPONENTTYPE *);

typedef struct {
    void *dl;
    fn_init_handle init_handle;
    fn_set_param set_param;
    fn_init_enc init_enc;
    fn_send_pic send_pic;
    fn_get_pkt get_pkt;
    fn_rel_out rel_out;
    fn_deinit_enc deinit_enc;
    fn_deinit_handle deinit_handle;
    EB_COMPONENTTYPE *handle;
    uint32_t w, h;
    int bit_depth_10;
    int eos_sent;
    int eos_received;
    int64_t next_pts;
    uint8_t *y, *u, *v;
    size_t y_bytes, uv_bytes;
    uint32_t *x_lut;
    uint32_t x_lut_src_w;
    uint8_t *out_buf;
    size_t out_cap;
} pico_svt_hevc_t;

static void set_err(char *error, const char *msg) {
    if (error) {
        snprintf(error, 256, "%s", msg);
    }
}

static inline uint8_t clamp_u8(int v) {
    return (uint8_t)(v < 0 ? 0 : (v > 255 ? 255 : v));
}

static inline uint16_t clamp_u10(int v) {
    return (uint16_t)(v < 0 ? 0 : (v > 1023 ? 1023 : v));
}

static inline __attribute__((always_inline)) void rgbx_to_yuv420_8_scalar_row(
    const uint8_t *restrict row0,
    const uint8_t *restrict row1,
    uint8_t *restrict yrow0,
    uint8_t *restrict yrow1,
    uint8_t *restrict urow,
    uint8_t *restrict vrow,
    uint32_t dx_start,
    uint32_t w,
    const int is_bgr
) {
    const uint32_t ri = is_bgr ? 2u : 0u;
    const uint32_t gi = 1u;
    const uint32_t bi = is_bgr ? 0u : 2u;
    for (uint32_t dx = dx_start; dx < w; dx += 2u) {
        const uint32_t cx = dx >> 1;
        const uint8_t *p00 = row0 + (size_t)dx * 4u;
        const uint8_t *p01 = p00 + 4u;
        const uint8_t *p10 = row1 + (size_t)dx * 4u;
        const uint8_t *p11 = p10 + 4u;
        int r00 = p00[ri], g00 = p00[gi], b00 = p00[bi];
        int r01 = p01[ri], g01 = p01[gi], b01 = p01[bi];
        int r10 = p10[ri], g10 = p10[gi], b10 = p10[bi];
        int r11 = p11[ri], g11 = p11[gi], b11 = p11[bi];
        yrow0[dx] = clamp_u8(((47 * r00 + 157 * g00 + 16 * b00 + 128) >> 8) + 16);
        yrow0[dx + 1u] = clamp_u8(((47 * r01 + 157 * g01 + 16 * b01 + 128) >> 8) + 16);
        yrow1[dx] = clamp_u8(((47 * r10 + 157 * g10 + 16 * b10 + 128) >> 8) + 16);
        yrow1[dx + 1u] = clamp_u8(((47 * r11 + 157 * g11 + 16 * b11 + 128) >> 8) + 16);
        urow[cx] = clamp_u8(((-26 * r00 - 87 * g00 + 112 * b00 + 128) >> 8) + 128);
        vrow[cx] = clamp_u8(((112 * r00 - 102 * g00 - 10 * b00 + 128) >> 8) + 128);
    }
}

static inline __attribute__((always_inline)) void rgbx_to_yuv420_8_same(
    const uint8_t *restrict src,
    uint32_t src_stride,
    uint8_t *restrict y_dst,
    uint8_t *restrict u_dst,
    uint8_t *restrict v_dst,
    uint32_t w,
    uint32_t h,
    const int is_bgr
) {
    const uint32_t cw = w >> 1;
    for (uint32_t dy = 0; dy < h; dy += 2u) {
        const uint8_t *restrict row0 = src + (size_t)dy * src_stride;
        const uint8_t *restrict row1 = row0 + src_stride;
        uint8_t *restrict yrow0 = y_dst + (size_t)dy * w;
        uint8_t *restrict yrow1 = yrow0 + w;
        uint8_t *restrict urow = u_dst + (size_t)(dy >> 1) * cw;
        uint8_t *restrict vrow = v_dst + (size_t)(dy >> 1) * cw;
        rgbx_to_yuv420_8_scalar_row(row0, row1, yrow0, yrow1, urow, vrow, 0, w, is_bgr);
    }
}

#if defined(__x86_64__) || defined(_M_X64)
#include <immintrin.h>

static int svt_simd_level(void) {
    static int cached = -1;
    int lvl = __atomic_load_n(&cached, __ATOMIC_ACQUIRE);
    if (lvl >= 0) return lvl;
    __builtin_cpu_init();
    if (__builtin_cpu_supports("avx2")) lvl = 2;
    else if (__builtin_cpu_supports("ssse3")) lvl = 1;
    else lvl = 0;
    __atomic_store_n(&cached, lvl, __ATOMIC_RELEASE);
    return lvl;
}

static __attribute__((noinline, target("ssse3"))) void rgbx_to_yuv420_8_ssse3(
    const uint8_t *restrict src,
    uint32_t src_stride,
    uint8_t *restrict y_dst,
    uint8_t *restrict u_dst,
    uint8_t *restrict v_dst,
    uint32_t w,
    uint32_t h,
    const int is_bgr
) {
    const int8_t ri = is_bgr ? 2 : 0;
    const int8_t bi = is_bgr ? 0 : 2;
    const __m128i shuf_r = _mm_setr_epi8(
        ri, -1, ri + 4, -1, ri + 8, -1, ri + 12, -1,
        -1, -1, -1, -1, -1, -1, -1, -1);
    const __m128i shuf_g = _mm_setr_epi8(
        1, -1, 5, -1, 9, -1, 13, -1,
        -1, -1, -1, -1, -1, -1, -1, -1);
    const __m128i shuf_b = _mm_setr_epi8(
        bi, -1, bi + 4, -1, bi + 8, -1, bi + 12, -1,
        -1, -1, -1, -1, -1, -1, -1, -1);
    const __m128i shuf_even = _mm_setr_epi8(
        0, 1, 4, 5, 8, 9, 12, 13,
        -1, -1, -1, -1, -1, -1, -1, -1);
    const __m128i c_y_r = _mm_set1_epi16(47);
    const __m128i c_y_g = _mm_set1_epi16(157);
    const __m128i c_y_b = _mm_set1_epi16(16);
    const __m128i c_u_r = _mm_set1_epi16(-26);
    const __m128i c_u_g = _mm_set1_epi16(-87);
    const __m128i c_u_b = _mm_set1_epi16(112);
    const __m128i c_v_r = _mm_set1_epi16(112);
    const __m128i c_v_g = _mm_set1_epi16(-102);
    const __m128i c_v_b = _mm_set1_epi16(-10);
    const __m128i c_128 = _mm_set1_epi16(128);
    const __m128i c_16 = _mm_set1_epi16(16);
    const uint32_t cw = w >> 1;
    const uint32_t vec_w = w & ~7u;

    for (uint32_t dy = 0; dy < h; dy += 2u) {
        const uint8_t *restrict row0 = src + (size_t)dy * src_stride;
        const uint8_t *restrict row1 = row0 + src_stride;
        uint8_t *restrict yrow0 = y_dst + (size_t)dy * w;
        uint8_t *restrict yrow1 = yrow0 + w;
        uint8_t *restrict urow = u_dst + (size_t)(dy >> 1) * cw;
        uint8_t *restrict vrow = v_dst + (size_t)(dy >> 1) * cw;

        for (uint32_t dx = 0; dx < vec_w; dx += 8u) {
            const uint8_t *s0 = row0 + (size_t)dx * 4u;
            const uint8_t *s1 = row1 + (size_t)dx * 4u;
            __m128i p0a = _mm_loadu_si128((const __m128i *)s0);
            __m128i p0b = _mm_loadu_si128((const __m128i *)(s0 + 16));
            __m128i r0 = _mm_unpacklo_epi64(_mm_shuffle_epi8(p0a, shuf_r), _mm_shuffle_epi8(p0b, shuf_r));
            __m128i g0 = _mm_unpacklo_epi64(_mm_shuffle_epi8(p0a, shuf_g), _mm_shuffle_epi8(p0b, shuf_g));
            __m128i b0 = _mm_unpacklo_epi64(_mm_shuffle_epi8(p0a, shuf_b), _mm_shuffle_epi8(p0b, shuf_b));

            // Y fits in unsigned uint16 (max 56,228 < 65,536): use logical srli_epi16.
            __m128i y0 = _mm_add_epi16(
                _mm_add_epi16(_mm_mullo_epi16(r0, c_y_r), _mm_mullo_epi16(g0, c_y_g)),
                _mm_add_epi16(_mm_mullo_epi16(b0, c_y_b), c_128));
            y0 = _mm_add_epi16(_mm_srli_epi16(y0, 8), c_16);
            _mm_storel_epi64((__m128i *)(yrow0 + dx), _mm_packus_epi16(y0, y0));

            // U/V use top-left even pixel p00 only; intermediates fit in signed int16.
            __m128i re = _mm_shuffle_epi8(r0, shuf_even);
            __m128i ge = _mm_shuffle_epi8(g0, shuf_even);
            __m128i be = _mm_shuffle_epi8(b0, shuf_even);
            __m128i u = _mm_add_epi16(
                _mm_add_epi16(_mm_mullo_epi16(re, c_u_r), _mm_mullo_epi16(ge, c_u_g)),
                _mm_add_epi16(_mm_mullo_epi16(be, c_u_b), c_128));
            __m128i v = _mm_add_epi16(
                _mm_add_epi16(_mm_mullo_epi16(re, c_v_r), _mm_mullo_epi16(ge, c_v_g)),
                _mm_add_epi16(_mm_mullo_epi16(be, c_v_b), c_128));
            u = _mm_add_epi16(_mm_srai_epi16(u, 8), c_128);
            v = _mm_add_epi16(_mm_srai_epi16(v, 8), c_128);
            uint32_t u32 = (uint32_t)_mm_cvtsi128_si32(_mm_packus_epi16(u, u));
            uint32_t v32 = (uint32_t)_mm_cvtsi128_si32(_mm_packus_epi16(v, v));
            memcpy(urow + (dx >> 1), &u32, 4);
            memcpy(vrow + (dx >> 1), &v32, 4);

            __m128i p1a = _mm_loadu_si128((const __m128i *)s1);
            __m128i p1b = _mm_loadu_si128((const __m128i *)(s1 + 16));
            __m128i r1 = _mm_unpacklo_epi64(_mm_shuffle_epi8(p1a, shuf_r), _mm_shuffle_epi8(p1b, shuf_r));
            __m128i g1 = _mm_unpacklo_epi64(_mm_shuffle_epi8(p1a, shuf_g), _mm_shuffle_epi8(p1b, shuf_g));
            __m128i b1 = _mm_unpacklo_epi64(_mm_shuffle_epi8(p1a, shuf_b), _mm_shuffle_epi8(p1b, shuf_b));
            __m128i y1 = _mm_add_epi16(
                _mm_add_epi16(_mm_mullo_epi16(r1, c_y_r), _mm_mullo_epi16(g1, c_y_g)),
                _mm_add_epi16(_mm_mullo_epi16(b1, c_y_b), c_128));
            y1 = _mm_add_epi16(_mm_srli_epi16(y1, 8), c_16);
            _mm_storel_epi64((__m128i *)(yrow1 + dx), _mm_packus_epi16(y1, y1));
        }

        if (vec_w < w) {
            rgbx_to_yuv420_8_scalar_row(row0, row1, yrow0, yrow1, urow, vrow, vec_w, w, is_bgr);
        }
    }
}

static __attribute__((noinline, target("avx2"))) void rgbx_to_yuv420_8_avx2(
    const uint8_t *restrict src,
    uint32_t src_stride,
    uint8_t *restrict y_dst,
    uint8_t *restrict u_dst,
    uint8_t *restrict v_dst,
    uint32_t w,
    uint32_t h,
    const int is_bgr
) {
    const int8_t ri = is_bgr ? 2 : 0;
    const int8_t bi = is_bgr ? 0 : 2;
    const __m256i shuf_r = _mm256_setr_epi8(
        ri, -1, ri + 4, -1, ri + 8, -1, ri + 12, -1,
        -1, -1, -1, -1, -1, -1, -1, -1,
        ri, -1, ri + 4, -1, ri + 8, -1, ri + 12, -1,
        -1, -1, -1, -1, -1, -1, -1, -1);
    const __m256i shuf_g = _mm256_setr_epi8(
        1, -1, 5, -1, 9, -1, 13, -1,
        -1, -1, -1, -1, -1, -1, -1, -1,
        1, -1, 5, -1, 9, -1, 13, -1,
        -1, -1, -1, -1, -1, -1, -1, -1);
    const __m256i shuf_b = _mm256_setr_epi8(
        bi, -1, bi + 4, -1, bi + 8, -1, bi + 12, -1,
        -1, -1, -1, -1, -1, -1, -1, -1,
        bi, -1, bi + 4, -1, bi + 8, -1, bi + 12, -1,
        -1, -1, -1, -1, -1, -1, -1, -1);
    const __m256i shuf_even16 = _mm256_setr_epi8(
        0, 1, 4, 5, 8, 9, 12, 13,
        -1, -1, -1, -1, -1, -1, -1, -1,
        0, 1, 4, 5, 8, 9, 12, 13,
        -1, -1, -1, -1, -1, -1, -1, -1);
    const __m256i c_y_r = _mm256_set1_epi16(47);
    const __m256i c_y_g = _mm256_set1_epi16(157);
    const __m256i c_y_b = _mm256_set1_epi16(16);
    const __m256i c_u_r = _mm256_set1_epi16(-26);
    const __m256i c_u_g = _mm256_set1_epi16(-87);
    const __m256i c_u_b = _mm256_set1_epi16(112);
    const __m256i c_v_r = _mm256_set1_epi16(112);
    const __m256i c_v_g = _mm256_set1_epi16(-102);
    const __m256i c_v_b = _mm256_set1_epi16(-10);
    const __m256i c_128 = _mm256_set1_epi16(128);
    const __m256i c_16 = _mm256_set1_epi16(16);
    const uint32_t cw = w >> 1;
    const uint32_t vec_w = w & ~31u;

    for (uint32_t dy = 0; dy < h; dy += 2u) {
        const uint8_t *restrict row0 = src + (size_t)dy * src_stride;
        const uint8_t *restrict row1 = row0 + src_stride;
        uint8_t *restrict yrow0 = y_dst + (size_t)dy * w;
        uint8_t *restrict yrow1 = yrow0 + w;
        uint8_t *restrict urow = u_dst + (size_t)(dy >> 1) * cw;
        uint8_t *restrict vrow = v_dst + (size_t)(dy >> 1) * cw;

        for (uint32_t dx = 0; dx < vec_w; dx += 32u) {
            const uint8_t *s0 = row0 + (size_t)dx * 4u;
            __m256i v0 = _mm256_loadu_si256((const __m256i *)s0);
            __m256i v1 = _mm256_loadu_si256((const __m256i *)(s0 + 32));
            __m256i v2 = _mm256_loadu_si256((const __m256i *)(s0 + 64));
            __m256i v3 = _mm256_loadu_si256((const __m256i *)(s0 + 96));

            __m256i a0 = _mm256_permute2x128_si256(v0, v1, 0x20);
            __m256i a1 = _mm256_permute2x128_si256(v0, v1, 0x31);
            __m256i b0 = _mm256_permute2x128_si256(v2, v3, 0x20);
            __m256i b1 = _mm256_permute2x128_si256(v2, v3, 0x31);

            __m256i ra = _mm256_unpacklo_epi64(_mm256_shuffle_epi8(a0, shuf_r), _mm256_shuffle_epi8(a1, shuf_r));
            __m256i ga = _mm256_unpacklo_epi64(_mm256_shuffle_epi8(a0, shuf_g), _mm256_shuffle_epi8(a1, shuf_g));
            __m256i ba = _mm256_unpacklo_epi64(_mm256_shuffle_epi8(a0, shuf_b), _mm256_shuffle_epi8(a1, shuf_b));
            __m256i rb = _mm256_unpacklo_epi64(_mm256_shuffle_epi8(b0, shuf_r), _mm256_shuffle_epi8(b1, shuf_r));
            __m256i gb = _mm256_unpacklo_epi64(_mm256_shuffle_epi8(b0, shuf_g), _mm256_shuffle_epi8(b1, shuf_g));
            __m256i bb = _mm256_unpacklo_epi64(_mm256_shuffle_epi8(b0, shuf_b), _mm256_shuffle_epi8(b1, shuf_b));

            // Y fits in unsigned uint16 (max 56,228 < 65,536): use logical srli_epi16.
            __m256i ya = _mm256_add_epi16(
                _mm256_add_epi16(_mm256_mullo_epi16(ra, c_y_r), _mm256_mullo_epi16(ga, c_y_g)),
                _mm256_add_epi16(_mm256_mullo_epi16(ba, c_y_b), c_128));
            __m256i yb = _mm256_add_epi16(
                _mm256_add_epi16(_mm256_mullo_epi16(rb, c_y_r), _mm256_mullo_epi16(gb, c_y_g)),
                _mm256_add_epi16(_mm256_mullo_epi16(bb, c_y_b), c_128));
            ya = _mm256_add_epi16(_mm256_srli_epi16(ya, 8), c_16);
            yb = _mm256_add_epi16(_mm256_srli_epi16(yb, 8), c_16);
            __m256i y0p = _mm256_permute4x64_epi64(_mm256_packus_epi16(ya, yb), 0xD8);
            _mm256_storeu_si256((__m256i *)(yrow0 + dx), y0p);

            // U/V use top-left even pixel p00 only; intermediates fit in signed int16.
            __m256i rea = _mm256_shuffle_epi8(ra, shuf_even16);
            __m256i reb = _mm256_shuffle_epi8(rb, shuf_even16);
            __m256i re = _mm256_unpacklo_epi64(
                _mm256_permute2x128_si256(rea, reb, 0x20),
                _mm256_permute2x128_si256(rea, reb, 0x31));
            __m256i gea = _mm256_shuffle_epi8(ga, shuf_even16);
            __m256i geb = _mm256_shuffle_epi8(gb, shuf_even16);
            __m256i ge = _mm256_unpacklo_epi64(
                _mm256_permute2x128_si256(gea, geb, 0x20),
                _mm256_permute2x128_si256(gea, geb, 0x31));
            __m256i bea = _mm256_shuffle_epi8(ba, shuf_even16);
            __m256i beb = _mm256_shuffle_epi8(bb, shuf_even16);
            __m256i be = _mm256_unpacklo_epi64(
                _mm256_permute2x128_si256(bea, beb, 0x20),
                _mm256_permute2x128_si256(bea, beb, 0x31));

            __m256i u = _mm256_add_epi16(
                _mm256_add_epi16(_mm256_mullo_epi16(re, c_u_r), _mm256_mullo_epi16(ge, c_u_g)),
                _mm256_add_epi16(_mm256_mullo_epi16(be, c_u_b), c_128));
            __m256i v = _mm256_add_epi16(
                _mm256_add_epi16(_mm256_mullo_epi16(re, c_v_r), _mm256_mullo_epi16(ge, c_v_g)),
                _mm256_add_epi16(_mm256_mullo_epi16(be, c_v_b), c_128));
            u = _mm256_add_epi16(_mm256_srai_epi16(u, 8), c_128);
            v = _mm256_add_epi16(_mm256_srai_epi16(v, 8), c_128);
            __m256i uv = _mm256_permute4x64_epi64(_mm256_packus_epi16(u, v), 0xD8);
            _mm_storeu_si128((__m128i *)(urow + (dx >> 1)), _mm256_castsi256_si128(uv));
            _mm_storeu_si128((__m128i *)(vrow + (dx >> 1)), _mm256_extracti128_si256(uv, 1));

            const uint8_t *s1 = row1 + (size_t)dx * 4u;
            v0 = _mm256_loadu_si256((const __m256i *)s1);
            v1 = _mm256_loadu_si256((const __m256i *)(s1 + 32));
            v2 = _mm256_loadu_si256((const __m256i *)(s1 + 64));
            v3 = _mm256_loadu_si256((const __m256i *)(s1 + 96));

            a0 = _mm256_permute2x128_si256(v0, v1, 0x20);
            a1 = _mm256_permute2x128_si256(v0, v1, 0x31);
            b0 = _mm256_permute2x128_si256(v2, v3, 0x20);
            b1 = _mm256_permute2x128_si256(v2, v3, 0x31);

            ra = _mm256_unpacklo_epi64(_mm256_shuffle_epi8(a0, shuf_r), _mm256_shuffle_epi8(a1, shuf_r));
            ga = _mm256_unpacklo_epi64(_mm256_shuffle_epi8(a0, shuf_g), _mm256_shuffle_epi8(a1, shuf_g));
            ba = _mm256_unpacklo_epi64(_mm256_shuffle_epi8(a0, shuf_b), _mm256_shuffle_epi8(a1, shuf_b));
            rb = _mm256_unpacklo_epi64(_mm256_shuffle_epi8(b0, shuf_r), _mm256_shuffle_epi8(b1, shuf_r));
            gb = _mm256_unpacklo_epi64(_mm256_shuffle_epi8(b0, shuf_g), _mm256_shuffle_epi8(b1, shuf_g));
            bb = _mm256_unpacklo_epi64(_mm256_shuffle_epi8(b0, shuf_b), _mm256_shuffle_epi8(b1, shuf_b));

            ya = _mm256_add_epi16(
                _mm256_add_epi16(_mm256_mullo_epi16(ra, c_y_r), _mm256_mullo_epi16(ga, c_y_g)),
                _mm256_add_epi16(_mm256_mullo_epi16(ba, c_y_b), c_128));
            yb = _mm256_add_epi16(
                _mm256_add_epi16(_mm256_mullo_epi16(rb, c_y_r), _mm256_mullo_epi16(gb, c_y_g)),
                _mm256_add_epi16(_mm256_mullo_epi16(bb, c_y_b), c_128));
            ya = _mm256_add_epi16(_mm256_srli_epi16(ya, 8), c_16);
            yb = _mm256_add_epi16(_mm256_srli_epi16(yb, 8), c_16);
            __m256i y1p = _mm256_permute4x64_epi64(_mm256_packus_epi16(ya, yb), 0xD8);
            _mm256_storeu_si256((__m256i *)(yrow1 + dx), y1p);
        }

        if (vec_w < w) {
            rgbx_to_yuv420_8_scalar_row(row0, row1, yrow0, yrow1, urow, vrow, vec_w, w, is_bgr);
        }
    }
}
#else
static int svt_simd_level(void) { return 0; }
#endif

static void rgbx_to_yuv420_8_same_dispatch(
    const uint8_t *restrict src,
    uint32_t src_stride,
    uint8_t *restrict y_dst,
    uint8_t *restrict u_dst,
    uint8_t *restrict v_dst,
    uint32_t w,
    uint32_t h,
    int is_bgr
) {
#if defined(__x86_64__) || defined(_M_X64)
    int lvl = svt_simd_level();
    if (lvl >= 2 && w >= 32u) {
        rgbx_to_yuv420_8_avx2(src, src_stride, y_dst, u_dst, v_dst, w, h, is_bgr);
        return;
    }
    if (lvl >= 1 && w >= 8u) {
        rgbx_to_yuv420_8_ssse3(src, src_stride, y_dst, u_dst, v_dst, w, h, is_bgr);
        return;
    }
#endif
    if (is_bgr) {
        rgbx_to_yuv420_8_same(src, src_stride, y_dst, u_dst, v_dst, w, h, 1);
    } else {
        rgbx_to_yuv420_8_same(src, src_stride, y_dst, u_dst, v_dst, w, h, 0);
    }
}

int pico_svt_hevc_rgbx_to_yuv420_8_test(
    int mode,
    const uint8_t *src,
    uint32_t w,
    uint32_t h,
    uint32_t stride,
    uint32_t fourcc,
    uint8_t *y,
    uint8_t *u,
    uint8_t *v
) {
    if (!src || !y || !u || !v || w == 0 || h == 0 || (w & 1u) || (h & 1u) ||
        w > (UINT32_MAX / 4u) || stride < w * 4u) {
        return -1;
    }
    int is_bgr = (fourcc == 0x34325258u || fourcc == 0x34325241u);
    switch (mode) {
        case 0:
            if (is_bgr) rgbx_to_yuv420_8_same(src, stride, y, u, v, w, h, 1);
            else rgbx_to_yuv420_8_same(src, stride, y, u, v, w, h, 0);
            return 0;
        case 1:
#if defined(__x86_64__) || defined(_M_X64)
            if (svt_simd_level() >= 1) {
                rgbx_to_yuv420_8_ssse3(src, stride, y, u, v, w, h, is_bgr);
                return 0;
            }
#endif
            return -1;
        case 2:
#if defined(__x86_64__) || defined(_M_X64)
            if (svt_simd_level() >= 2) {
                rgbx_to_yuv420_8_avx2(src, stride, y, u, v, w, h, is_bgr);
                return 0;
            }
#endif
            return -1;
        case 3:
            rgbx_to_yuv420_8_same_dispatch(src, stride, y, u, v, w, h, is_bgr);
            return 0;
        default:
            return -1;
    }
}

static inline __attribute__((always_inline)) void rgbx_to_yuv420_8_scaled(
    const uint8_t *restrict src,
    uint32_t src_h,
    uint32_t src_stride,
    const uint32_t *restrict x_lut,
    uint8_t *restrict y_dst,
    uint8_t *restrict u_dst,
    uint8_t *restrict v_dst,
    uint32_t w,
    uint32_t h,
    const int is_bgr
) {
    const uint32_t ri = is_bgr ? 2u : 0u;
    const uint32_t gi = 1u;
    const uint32_t bi = is_bgr ? 0u : 2u;
    const uint32_t cw = w >> 1;
    for (uint32_t dy = 0; dy < h; dy += 2u) {
        const uint8_t *restrict row0 = src + (size_t)((uint64_t)dy * src_h / h) * src_stride;
        const uint8_t *restrict row1 = src + (size_t)((uint64_t)(dy + 1u) * src_h / h) * src_stride;
        uint8_t *restrict yrow0 = y_dst + (size_t)dy * w;
        uint8_t *restrict yrow1 = yrow0 + w;
        uint8_t *restrict urow = u_dst + (size_t)(dy >> 1) * cw;
        uint8_t *restrict vrow = v_dst + (size_t)(dy >> 1) * cw;
        for (uint32_t cx = 0; cx < cw; ++cx) {
            const uint32_t dx = cx << 1;
            const uint32_t o0 = x_lut[dx];
            const uint32_t o1 = x_lut[dx + 1u];
            const uint8_t *p00 = row0 + o0;
            const uint8_t *p01 = row0 + o1;
            const uint8_t *p10 = row1 + o0;
            const uint8_t *p11 = row1 + o1;
            int r00 = p00[ri], g00 = p00[gi], b00 = p00[bi];
            int r01 = p01[ri], g01 = p01[gi], b01 = p01[bi];
            int r10 = p10[ri], g10 = p10[gi], b10 = p10[bi];
            int r11 = p11[ri], g11 = p11[gi], b11 = p11[bi];
            yrow0[dx] = clamp_u8(((47 * r00 + 157 * g00 + 16 * b00 + 128) >> 8) + 16);
            yrow0[dx + 1u] = clamp_u8(((47 * r01 + 157 * g01 + 16 * b01 + 128) >> 8) + 16);
            yrow1[dx] = clamp_u8(((47 * r10 + 157 * g10 + 16 * b10 + 128) >> 8) + 16);
            yrow1[dx + 1u] = clamp_u8(((47 * r11 + 157 * g11 + 16 * b11 + 128) >> 8) + 16);
            urow[cx] = clamp_u8(((-26 * r00 - 87 * g00 + 112 * b00 + 128) >> 8) + 128);
            vrow[cx] = clamp_u8(((112 * r00 - 102 * g00 - 10 * b00 + 128) >> 8) + 128);
        }
    }
}

static inline __attribute__((always_inline)) void rgbx_to_yuv420_10_scalar_row(
    const uint8_t *restrict row0,
    const uint8_t *restrict row1,
    uint16_t *restrict yrow0,
    uint16_t *restrict yrow1,
    uint16_t *restrict urow,
    uint16_t *restrict vrow,
    uint32_t dx_start,
    uint32_t w,
    const int is_bgr
) {
    const uint32_t ri = is_bgr ? 2u : 0u;
    const uint32_t gi = 1u;
    const uint32_t bi = is_bgr ? 0u : 2u;
    for (uint32_t dx = dx_start; dx < w; dx += 2u) {
        const uint32_t cx = dx >> 1;
        const uint8_t *p00 = row0 + (size_t)dx * 4u;
        const uint8_t *p01 = p00 + 4u;
        const uint8_t *p10 = row1 + (size_t)dx * 4u;
        const uint8_t *p11 = p10 + 4u;
        int r00 = p00[ri], g00 = p00[gi], b00 = p00[bi];
        int r01 = p01[ri], g01 = p01[gi], b01 = p01[bi];
        int r10 = p10[ri], g10 = p10[gi], b10 = p10[bi];
        int r11 = p11[ri], g11 = p11[gi], b11 = p11[bi];
        yrow0[dx] = clamp_u10((((47 * r00 + 157 * g00 + 16 * b00 + 128) >> 8) + 16) << 2);
        yrow0[dx + 1u] = clamp_u10((((47 * r01 + 157 * g01 + 16 * b01 + 128) >> 8) + 16) << 2);
        yrow1[dx] = clamp_u10((((47 * r10 + 157 * g10 + 16 * b10 + 128) >> 8) + 16) << 2);
        yrow1[dx + 1u] = clamp_u10((((47 * r11 + 157 * g11 + 16 * b11 + 128) >> 8) + 16) << 2);
        urow[cx] = clamp_u10((((-26 * r00 - 87 * g00 + 112 * b00 + 128) >> 8) + 128) << 2);
        vrow[cx] = clamp_u10((((112 * r00 - 102 * g00 - 10 * b00 + 128) >> 8) + 128) << 2);
    }
}

static inline __attribute__((always_inline)) void rgbx_to_yuv420_10_same(
    const uint8_t *restrict src,
    uint32_t src_stride,
    uint16_t *restrict y_dst,
    uint16_t *restrict u_dst,
    uint16_t *restrict v_dst,
    uint32_t w,
    uint32_t h,
    const int is_bgr
) {
    const uint32_t cw = w >> 1;
    for (uint32_t dy = 0; dy < h; dy += 2u) {
        const uint8_t *restrict row0 = src + (size_t)dy * src_stride;
        const uint8_t *restrict row1 = row0 + src_stride;
        uint16_t *restrict yrow0 = y_dst + (size_t)dy * w;
        uint16_t *restrict yrow1 = yrow0 + w;
        uint16_t *restrict urow = u_dst + (size_t)(dy >> 1) * cw;
        uint16_t *restrict vrow = v_dst + (size_t)(dy >> 1) * cw;
        rgbx_to_yuv420_10_scalar_row(row0, row1, yrow0, yrow1, urow, vrow, 0, w, is_bgr);
    }
}

#if defined(__x86_64__) || defined(_M_X64)
static __attribute__((noinline, target("ssse3"))) void rgbx_to_yuv420_10_ssse3(
    const uint8_t *restrict src,
    uint32_t src_stride,
    uint16_t *restrict y_dst,
    uint16_t *restrict u_dst,
    uint16_t *restrict v_dst,
    uint32_t w,
    uint32_t h,
    const int is_bgr
) {
    const int8_t ri = is_bgr ? 2 : 0;
    const int8_t bi = is_bgr ? 0 : 2;
    const __m128i shuf_r = _mm_setr_epi8(
        ri, -1, ri + 4, -1, ri + 8, -1, ri + 12, -1, -1, -1, -1, -1, -1, -1, -1, -1);
    const __m128i shuf_g = _mm_setr_epi8(
        1, -1, 5, -1, 9, -1, 13, -1, -1, -1, -1, -1, -1, -1, -1, -1);
    const __m128i shuf_b = _mm_setr_epi8(
        bi, -1, bi + 4, -1, bi + 8, -1, bi + 12, -1, -1, -1, -1, -1, -1, -1, -1, -1);
    const __m128i shuf_even = _mm_setr_epi8(
        0, 1, 4, 5, 8, 9, 12, 13, -1, -1, -1, -1, -1, -1, -1, -1);
    const __m128i c_y_r = _mm_set1_epi16(47);
    const __m128i c_y_g = _mm_set1_epi16(157);
    const __m128i c_y_b = _mm_set1_epi16(16);
    const __m128i c_u_r = _mm_set1_epi16(-26);
    const __m128i c_u_g = _mm_set1_epi16(-87);
    const __m128i c_u_b = _mm_set1_epi16(112);
    const __m128i c_v_r = _mm_set1_epi16(112);
    const __m128i c_v_g = _mm_set1_epi16(-102);
    const __m128i c_v_b = _mm_set1_epi16(-10);
    const __m128i c_128 = _mm_set1_epi16(128);
    const __m128i c_16 = _mm_set1_epi16(16);
    const uint32_t cw = w >> 1;
    const uint32_t vec_w = w & ~7u;

    for (uint32_t dy = 0; dy < h; dy += 2u) {
        const uint8_t *restrict row0 = src + (size_t)dy * src_stride;
        const uint8_t *restrict row1 = row0 + src_stride;
        uint16_t *restrict yrow0 = y_dst + (size_t)dy * w;
        uint16_t *restrict yrow1 = yrow0 + w;
        uint16_t *restrict urow = u_dst + (size_t)(dy >> 1) * cw;
        uint16_t *restrict vrow = v_dst + (size_t)(dy >> 1) * cw;

        for (uint32_t dx = 0; dx < vec_w; dx += 8u) {
            const uint8_t *s0 = row0 + (size_t)dx * 4u;
            const uint8_t *s1 = row1 + (size_t)dx * 4u;
            __m128i p0a = _mm_loadu_si128((const __m128i *)s0);
            __m128i p0b = _mm_loadu_si128((const __m128i *)(s0 + 16));
            __m128i r0 = _mm_unpacklo_epi64(_mm_shuffle_epi8(p0a, shuf_r), _mm_shuffle_epi8(p0b, shuf_r));
            __m128i g0 = _mm_unpacklo_epi64(_mm_shuffle_epi8(p0a, shuf_g), _mm_shuffle_epi8(p0b, shuf_g));
            __m128i b0 = _mm_unpacklo_epi64(_mm_shuffle_epi8(p0a, shuf_b), _mm_shuffle_epi8(p0b, shuf_b));

            __m128i y0 = _mm_add_epi16(
                _mm_add_epi16(_mm_mullo_epi16(r0, c_y_r), _mm_mullo_epi16(g0, c_y_g)),
                _mm_add_epi16(_mm_mullo_epi16(b0, c_y_b), c_128));
            y0 = _mm_slli_epi16(_mm_add_epi16(_mm_srli_epi16(y0, 8), c_16), 2);
            _mm_storeu_si128((__m128i *)(yrow0 + dx), y0);

            __m128i re = _mm_shuffle_epi8(r0, shuf_even);
            __m128i ge = _mm_shuffle_epi8(g0, shuf_even);
            __m128i be = _mm_shuffle_epi8(b0, shuf_even);
            __m128i u = _mm_add_epi16(
                _mm_add_epi16(_mm_mullo_epi16(re, c_u_r), _mm_mullo_epi16(ge, c_u_g)),
                _mm_add_epi16(_mm_mullo_epi16(be, c_u_b), c_128));
            __m128i v = _mm_add_epi16(
                _mm_add_epi16(_mm_mullo_epi16(re, c_v_r), _mm_mullo_epi16(ge, c_v_g)),
                _mm_add_epi16(_mm_mullo_epi16(be, c_v_b), c_128));
            u = _mm_slli_epi16(_mm_add_epi16(_mm_srai_epi16(u, 8), c_128), 2);
            v = _mm_slli_epi16(_mm_add_epi16(_mm_srai_epi16(v, 8), c_128), 2);
            _mm_storel_epi64((__m128i *)(urow + (dx >> 1)), u);
            _mm_storel_epi64((__m128i *)(vrow + (dx >> 1)), v);

            __m128i p1a = _mm_loadu_si128((const __m128i *)s1);
            __m128i p1b = _mm_loadu_si128((const __m128i *)(s1 + 16));
            __m128i r1 = _mm_unpacklo_epi64(_mm_shuffle_epi8(p1a, shuf_r), _mm_shuffle_epi8(p1b, shuf_r));
            __m128i g1 = _mm_unpacklo_epi64(_mm_shuffle_epi8(p1a, shuf_g), _mm_shuffle_epi8(p1b, shuf_g));
            __m128i b1 = _mm_unpacklo_epi64(_mm_shuffle_epi8(p1a, shuf_b), _mm_shuffle_epi8(p1b, shuf_b));
            __m128i y1 = _mm_add_epi16(
                _mm_add_epi16(_mm_mullo_epi16(r1, c_y_r), _mm_mullo_epi16(g1, c_y_g)),
                _mm_add_epi16(_mm_mullo_epi16(b1, c_y_b), c_128));
            y1 = _mm_slli_epi16(_mm_add_epi16(_mm_srli_epi16(y1, 8), c_16), 2);
            _mm_storeu_si128((__m128i *)(yrow1 + dx), y1);
        }
        if (vec_w < w) {
            rgbx_to_yuv420_10_scalar_row(row0, row1, yrow0, yrow1, urow, vrow, vec_w, w, is_bgr);
        }
    }
}

static __attribute__((noinline, target("avx2"))) void rgbx_to_yuv420_10_avx2(
    const uint8_t *restrict src,
    uint32_t src_stride,
    uint16_t *restrict y_dst,
    uint16_t *restrict u_dst,
    uint16_t *restrict v_dst,
    uint32_t w,
    uint32_t h,
    const int is_bgr
) {
    const int8_t ri = is_bgr ? 2 : 0;
    const int8_t bi = is_bgr ? 0 : 2;
    const __m256i shuf_r = _mm256_setr_epi8(
        ri, -1, ri + 4, -1, ri + 8, -1, ri + 12, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        ri, -1, ri + 4, -1, ri + 8, -1, ri + 12, -1, -1, -1, -1, -1, -1, -1, -1, -1);
    const __m256i shuf_g = _mm256_setr_epi8(
        1, -1, 5, -1, 9, -1, 13, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        1, -1, 5, -1, 9, -1, 13, -1, -1, -1, -1, -1, -1, -1, -1, -1);
    const __m256i shuf_b = _mm256_setr_epi8(
        bi, -1, bi + 4, -1, bi + 8, -1, bi + 12, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        bi, -1, bi + 4, -1, bi + 8, -1, bi + 12, -1, -1, -1, -1, -1, -1, -1, -1, -1);
    const __m256i shuf_even16 = _mm256_setr_epi8(
        0, 1, 4, 5, 8, 9, 12, 13, -1, -1, -1, -1, -1, -1, -1, -1,
        0, 1, 4, 5, 8, 9, 12, 13, -1, -1, -1, -1, -1, -1, -1, -1);
    const __m256i c_y_r = _mm256_set1_epi16(47);
    const __m256i c_y_g = _mm256_set1_epi16(157);
    const __m256i c_y_b = _mm256_set1_epi16(16);
    const __m256i c_u_r = _mm256_set1_epi16(-26);
    const __m256i c_u_g = _mm256_set1_epi16(-87);
    const __m256i c_u_b = _mm256_set1_epi16(112);
    const __m256i c_v_r = _mm256_set1_epi16(112);
    const __m256i c_v_g = _mm256_set1_epi16(-102);
    const __m256i c_v_b = _mm256_set1_epi16(-10);
    const __m256i c_128 = _mm256_set1_epi16(128);
    const __m256i c_16 = _mm256_set1_epi16(16);
    const uint32_t cw = w >> 1;
    const uint32_t vec_w = w & ~15u;

    for (uint32_t dy = 0; dy < h; dy += 2u) {
        const uint8_t *restrict row0 = src + (size_t)dy * src_stride;
        const uint8_t *restrict row1 = row0 + src_stride;
        uint16_t *restrict yrow0 = y_dst + (size_t)dy * w;
        uint16_t *restrict yrow1 = yrow0 + w;
        uint16_t *restrict urow = u_dst + (size_t)(dy >> 1) * cw;
        uint16_t *restrict vrow = v_dst + (size_t)(dy >> 1) * cw;

        for (uint32_t dx = 0; dx < vec_w; dx += 16u) {
            const uint8_t *s0 = row0 + (size_t)dx * 4u;
            __m256i v0 = _mm256_loadu_si256((const __m256i *)s0);
            __m256i v1 = _mm256_loadu_si256((const __m256i *)(s0 + 32));
            __m256i a0 = _mm256_permute2x128_si256(v0, v1, 0x20);
            __m256i a1 = _mm256_permute2x128_si256(v0, v1, 0x31);
            __m256i ra = _mm256_unpacklo_epi64(_mm256_shuffle_epi8(a0, shuf_r), _mm256_shuffle_epi8(a1, shuf_r));
            __m256i ga = _mm256_unpacklo_epi64(_mm256_shuffle_epi8(a0, shuf_g), _mm256_shuffle_epi8(a1, shuf_g));
            __m256i ba = _mm256_unpacklo_epi64(_mm256_shuffle_epi8(a0, shuf_b), _mm256_shuffle_epi8(a1, shuf_b));

            __m256i y0 = _mm256_add_epi16(
                _mm256_add_epi16(_mm256_mullo_epi16(ra, c_y_r), _mm256_mullo_epi16(ga, c_y_g)),
                _mm256_add_epi16(_mm256_mullo_epi16(ba, c_y_b), c_128));
            y0 = _mm256_slli_epi16(_mm256_add_epi16(_mm256_srli_epi16(y0, 8), c_16), 2);
            _mm256_storeu_si256((__m256i *)(yrow0 + dx), y0);

            __m256i rea = _mm256_shuffle_epi8(ra, shuf_even16);
            __m256i gea = _mm256_shuffle_epi8(ga, shuf_even16);
            __m256i bea = _mm256_shuffle_epi8(ba, shuf_even16);
            __m128i re = _mm_unpacklo_epi64(_mm256_castsi256_si128(rea), _mm256_extracti128_si256(rea, 1));
            __m128i ge = _mm_unpacklo_epi64(_mm256_castsi256_si128(gea), _mm256_extracti128_si256(gea, 1));
            __m128i be = _mm_unpacklo_epi64(_mm256_castsi256_si128(bea), _mm256_extracti128_si256(bea, 1));
            __m128i u = _mm_add_epi16(
                _mm_add_epi16(_mm_mullo_epi16(re, _mm256_castsi256_si128(c_u_r)),
                              _mm_mullo_epi16(ge, _mm256_castsi256_si128(c_u_g))),
                _mm_add_epi16(_mm_mullo_epi16(be, _mm256_castsi256_si128(c_u_b)),
                              _mm256_castsi256_si128(c_128)));
            __m128i v = _mm_add_epi16(
                _mm_add_epi16(_mm_mullo_epi16(re, _mm256_castsi256_si128(c_v_r)),
                              _mm_mullo_epi16(ge, _mm256_castsi256_si128(c_v_g))),
                _mm_add_epi16(_mm_mullo_epi16(be, _mm256_castsi256_si128(c_v_b)),
                              _mm256_castsi256_si128(c_128)));
            u = _mm_slli_epi16(_mm_add_epi16(_mm_srai_epi16(u, 8), _mm256_castsi256_si128(c_128)), 2);
            v = _mm_slli_epi16(_mm_add_epi16(_mm_srai_epi16(v, 8), _mm256_castsi256_si128(c_128)), 2);
            _mm_storeu_si128((__m128i *)(urow + (dx >> 1)), u);
            _mm_storeu_si128((__m128i *)(vrow + (dx >> 1)), v);

            const uint8_t *s1 = row1 + (size_t)dx * 4u;
            v0 = _mm256_loadu_si256((const __m256i *)s1);
            v1 = _mm256_loadu_si256((const __m256i *)(s1 + 32));
            a0 = _mm256_permute2x128_si256(v0, v1, 0x20);
            a1 = _mm256_permute2x128_si256(v0, v1, 0x31);
            ra = _mm256_unpacklo_epi64(_mm256_shuffle_epi8(a0, shuf_r), _mm256_shuffle_epi8(a1, shuf_r));
            ga = _mm256_unpacklo_epi64(_mm256_shuffle_epi8(a0, shuf_g), _mm256_shuffle_epi8(a1, shuf_g));
            ba = _mm256_unpacklo_epi64(_mm256_shuffle_epi8(a0, shuf_b), _mm256_shuffle_epi8(a1, shuf_b));
            __m256i y1 = _mm256_add_epi16(
                _mm256_add_epi16(_mm256_mullo_epi16(ra, c_y_r), _mm256_mullo_epi16(ga, c_y_g)),
                _mm256_add_epi16(_mm256_mullo_epi16(ba, c_y_b), c_128));
            y1 = _mm256_slli_epi16(_mm256_add_epi16(_mm256_srli_epi16(y1, 8), c_16), 2);
            _mm256_storeu_si256((__m256i *)(yrow1 + dx), y1);
        }
        if (vec_w < w) {
            rgbx_to_yuv420_10_scalar_row(row0, row1, yrow0, yrow1, urow, vrow, vec_w, w, is_bgr);
        }
    }
}
#endif

static void rgbx_to_yuv420_10_same_dispatch(
    const uint8_t *restrict src,
    uint32_t src_stride,
    uint16_t *restrict y_dst,
    uint16_t *restrict u_dst,
    uint16_t *restrict v_dst,
    uint32_t w,
    uint32_t h,
    int is_bgr
) {
#if defined(__x86_64__) || defined(_M_X64)
    int lvl = svt_simd_level();
    if (lvl >= 2 && w >= 16u) {
        rgbx_to_yuv420_10_avx2(src, src_stride, y_dst, u_dst, v_dst, w, h, is_bgr);
        return;
    }
    if (lvl >= 1 && w >= 8u) {
        rgbx_to_yuv420_10_ssse3(src, src_stride, y_dst, u_dst, v_dst, w, h, is_bgr);
        return;
    }
#endif
    rgbx_to_yuv420_10_same(src, src_stride, y_dst, u_dst, v_dst, w, h, is_bgr ? 1 : 0);
}

int pico_svt_hevc_rgbx_to_yuv420_10_test(
    int mode,
    const uint8_t *src,
    uint32_t w,
    uint32_t h,
    uint32_t stride,
    uint32_t fourcc,
    uint16_t *y,
    uint16_t *u,
    uint16_t *v
) {
    if (!src || !y || !u || !v || w == 0 || h == 0 || (w & 1u) || (h & 1u) ||
        w > (UINT32_MAX / 4u) || stride < w * 4u) {
        return -1;
    }
    int is_bgr = (fourcc == 0x34325258u || fourcc == 0x34325241u);
    switch (mode) {
        case 0:
            rgbx_to_yuv420_10_same(src, stride, y, u, v, w, h, is_bgr ? 1 : 0);
            return 0;
        case 1:
#if defined(__x86_64__) || defined(_M_X64)
            if (svt_simd_level() >= 1) {
                rgbx_to_yuv420_10_ssse3(src, stride, y, u, v, w, h, is_bgr);
                return 0;
            }
#endif
            return -1;
        case 2:
#if defined(__x86_64__) || defined(_M_X64)
            if (svt_simd_level() >= 2) {
                rgbx_to_yuv420_10_avx2(src, stride, y, u, v, w, h, is_bgr);
                return 0;
            }
#endif
            return -1;
        case 3:
            rgbx_to_yuv420_10_same_dispatch(src, stride, y, u, v, w, h, is_bgr);
            return 0;
        default:
            return -1;
    }
}

static inline __attribute__((always_inline)) void rgbx_to_yuv420_10_scaled(
    const uint8_t *restrict src,
    uint32_t src_h,
    uint32_t src_stride,
    const uint32_t *restrict x_lut,
    uint16_t *restrict y_dst,
    uint16_t *restrict u_dst,
    uint16_t *restrict v_dst,
    uint32_t w,
    uint32_t h,
    const int is_bgr
) {
    const uint32_t ri = is_bgr ? 2u : 0u;
    const uint32_t gi = 1u;
    const uint32_t bi = is_bgr ? 0u : 2u;
    const uint32_t cw = w >> 1;
    for (uint32_t dy = 0; dy < h; dy += 2u) {
        const uint8_t *restrict row0 = src + (size_t)((uint64_t)dy * src_h / h) * src_stride;
        const uint8_t *restrict row1 = src + (size_t)((uint64_t)(dy + 1u) * src_h / h) * src_stride;
        uint16_t *restrict yrow0 = y_dst + (size_t)dy * w;
        uint16_t *restrict yrow1 = yrow0 + w;
        uint16_t *restrict urow = u_dst + (size_t)(dy >> 1) * cw;
        uint16_t *restrict vrow = v_dst + (size_t)(dy >> 1) * cw;
        for (uint32_t cx = 0; cx < cw; ++cx) {
            const uint32_t dx = cx << 1;
            const uint32_t o0 = x_lut[dx];
            const uint32_t o1 = x_lut[dx + 1u];
            const uint8_t *p00 = row0 + o0;
            const uint8_t *p01 = row0 + o1;
            const uint8_t *p10 = row1 + o0;
            const uint8_t *p11 = row1 + o1;
            int r00 = p00[ri], g00 = p00[gi], b00 = p00[bi];
            int r01 = p01[ri], g01 = p01[gi], b01 = p01[bi];
            int r10 = p10[ri], g10 = p10[gi], b10 = p10[bi];
            int r11 = p11[ri], g11 = p11[gi], b11 = p11[bi];
            yrow0[dx] = clamp_u10((((47 * r00 + 157 * g00 + 16 * b00 + 128) >> 8) + 16) << 2);
            yrow0[dx + 1u] = clamp_u10((((47 * r01 + 157 * g01 + 16 * b01 + 128) >> 8) + 16) << 2);
            yrow1[dx] = clamp_u10((((47 * r10 + 157 * g10 + 16 * b10 + 128) >> 8) + 16) << 2);
            yrow1[dx + 1u] = clamp_u10((((47 * r11 + 157 * g11 + 16 * b11 + 128) >> 8) + 16) << 2);
            urow[cx] = clamp_u10((((-26 * r00 - 87 * g00 + 112 * b00 + 128) >> 8) + 128) << 2);
            vrow[cx] = clamp_u10((((112 * r00 - 102 * g00 - 10 * b00 + 128) >> 8) + 128) << 2);
        }
    }
}

// Convert packed RGBX/BGRX to BT.709 limited-range YUV420p (8-bit or 10-bit).
static void rgbx_to_yuv420(
    pico_svt_hevc_t *s,
    const uint8_t *restrict src,
    uint32_t src_w,
    uint32_t src_h,
    uint32_t src_stride,
    uint32_t drm_fourcc
) {
    // XR24 (0x34325258) / AR24 (0x34325241) store [B, G, R, X] in little-endian.
    // XB24 (0x34324258) / AB24 (0x34324241) / 0 (rgb0) store [R, G, B, X].
    const int is_bgr = (drm_fourcc == 0x34325258u || drm_fourcc == 0x34325241u);
    const uint32_t w = s->w;
    const uint32_t h = s->h;
    const int same_size = (src_w == w && src_h == h);

    if (!same_size && s->x_lut_src_w != src_w) {
        uint32_t *restrict lut = s->x_lut;
        for (uint32_t dx = 0; dx < w; ++dx) {
            lut[dx] = (uint32_t)(((uint64_t)dx * src_w) / w) * 4u;
        }
        s->x_lut_src_w = src_w;
    }

    if (!s->bit_depth_10) {
        uint8_t *restrict y_dst = s->y;
        uint8_t *restrict u_dst = s->u;
        uint8_t *restrict v_dst = s->v;
        if (same_size) {
            rgbx_to_yuv420_8_same_dispatch(src, src_stride, y_dst, u_dst, v_dst, w, h, is_bgr);
        } else {
            const uint32_t *restrict x_lut = s->x_lut;
            if (is_bgr) {
                rgbx_to_yuv420_8_scaled(src, src_h, src_stride, x_lut, y_dst, u_dst, v_dst, w, h, 1);
            } else {
                rgbx_to_yuv420_8_scaled(src, src_h, src_stride, x_lut, y_dst, u_dst, v_dst, w, h, 0);
            }
        }
    } else {
        uint16_t *restrict y_dst = (uint16_t *)s->y;
        uint16_t *restrict u_dst = (uint16_t *)s->u;
        uint16_t *restrict v_dst = (uint16_t *)s->v;
        if (same_size) {
            rgbx_to_yuv420_10_same_dispatch(src, src_stride, y_dst, u_dst, v_dst, w, h, is_bgr);
        } else {
            const uint32_t *restrict x_lut = s->x_lut;
            if (is_bgr) {
                rgbx_to_yuv420_10_scaled(src, src_h, src_stride, x_lut, y_dst, u_dst, v_dst, w, h, 1);
            } else {
                rgbx_to_yuv420_10_scaled(src, src_h, src_stride, x_lut, y_dst, u_dst, v_dst, w, h, 0);
            }
        }
    }
}

static int copy_packet(pico_svt_hevc_t *s, EB_BUFFERHEADERTYPE *out, const uint8_t **out_data, int64_t *out_pts, char *error) {
    size_t len = out->nFilledLen;
    if (len > s->out_cap) {
        size_t cap = len + 65536;
        uint8_t *nb = realloc(s->out_buf, cap);
        if (!nb) {
            set_err(error, "SVT-HEVC out of memory copying packet");
            return -1;
        }
        s->out_buf = nb;
        s->out_cap = cap;
    }
    if (len > 0) {
        memcpy(s->out_buf, out->pBuffer, len);
    }
    *out_data = s->out_buf;
    *out_pts = out->pts;
    return (int)len;
}

void pico_svt_hevc_close(void *ctx_ptr) {
    pico_svt_hevc_t *s = (pico_svt_hevc_t *)ctx_ptr;
    if (!s) return;
    if (s->handle) {
        if (!s->eos_received && s->send_pic && s->get_pkt && s->rel_out) {
            if (!s->eos_sent) {
                EB_BUFFERHEADERTYPE eos;
                memset(&eos, 0, sizeof(eos));
                eos.nSize = sizeof(eos);
                eos.nFlags = EB_BUFFERFLAG_EOS;
                s->send_pic(s->handle, &eos);
                s->eos_sent = 1;
            }
            EB_BUFFERHEADERTYPE *out = NULL;
            while (s->get_pkt(s->handle, &out, 1) == EB_ErrorNone && out) {
                uint32_t fl = out->nFlags;
                s->rel_out(&out);
                if (fl & EB_BUFFERFLAG_EOS) {
                    s->eos_received = 1;
                    break;
                }
            }
        }
        if (s->deinit_enc) s->deinit_enc(s->handle);
        if (s->deinit_handle) s->deinit_handle(s->handle);
        s->handle = NULL;
    }
    free(s->y);
    free(s->u);
    free(s->v);
    free(s->x_lut);
    free(s->out_buf);
    if (s->dl) dlclose(s->dl);
    free(s);
}

void *pico_svt_hevc_open(uint32_t w, uint32_t h, int fps, int kbps, int bit_depth_10, char *error) {
    if (w < 64 || h < 64 || (w & 1u) != 0 || (h & 1u) != 0 || fps < 15 || kbps < 500) {
        set_err(error, "invalid SVT-HEVC parameters");
        return NULL;
    }
    pico_svt_hevc_t *s = calloc(1, sizeof(*s));
    if (!s) {
        set_err(error, "SVT-HEVC allocation failed");
        return NULL;
    }
    s->w = w;
    s->h = h;
    s->bit_depth_10 = bit_depth_10 ? 1 : 0;
    s->dl = dlopen("libSvtHevcEnc.so.1", RTLD_NOW | RTLD_LOCAL);
    if (!s->dl) {
        set_err(error, "failed to load libSvtHevcEnc.so.1");
        pico_svt_hevc_close(s);
        return NULL;
    }
    s->init_handle = (fn_init_handle)dlsym(s->dl, "EbInitHandle");
    s->set_param = (fn_set_param)dlsym(s->dl, "EbH265EncSetParameter");
    s->init_enc = (fn_init_enc)dlsym(s->dl, "EbInitEncoder");
    s->send_pic = (fn_send_pic)dlsym(s->dl, "EbH265EncSendPicture");
    s->get_pkt = (fn_get_pkt)dlsym(s->dl, "EbH265GetPacket");
    s->rel_out = (fn_rel_out)dlsym(s->dl, "EbH265ReleaseOutBuffer");
    s->deinit_enc = (fn_deinit_enc)dlsym(s->dl, "EbDeinitEncoder");
    s->deinit_handle = (fn_deinit_handle)dlsym(s->dl, "EbDeinitHandle");
    if (!s->init_handle || !s->set_param || !s->init_enc || !s->send_pic ||
        !s->get_pkt || !s->rel_out || !s->deinit_enc || !s->deinit_handle) {
        set_err(error, "missing SVT-HEVC symbols in libSvtHevcEnc.so.1");
        pico_svt_hevc_close(s);
        return NULL;
    }

    size_t bpp = s->bit_depth_10 ? 2u : 1u;
    s->y_bytes = (size_t)w * h * bpp;
    s->uv_bytes = (size_t)(w >> 1) * (h >> 1) * bpp;
    s->y = calloc(1, s->y_bytes);
    s->u = calloc(1, s->uv_bytes);
    s->v = calloc(1, s->uv_bytes);
    s->x_lut = malloc((size_t)w * sizeof(uint32_t));
    if (!s->y || !s->u || !s->v || !s->x_lut) {
        set_err(error, "SVT-HEVC YUV buffer allocation failed");
        pico_svt_hevc_close(s);
        return NULL;
    }

    EB_H265_ENC_CONFIGURATION cfg;
    memset(&cfg, 0, sizeof(cfg));
    EB_ERRORTYPE r = s->init_handle(&s->handle, NULL, &cfg);
    if (r != EB_ErrorNone || !s->handle) {
        char msg[128];
        snprintf(msg, sizeof(msg), "EbInitHandle failed: 0x%x", (unsigned)r);
        set_err(error, msg);
        pico_svt_hevc_close(s);
        return NULL;
    }

    cfg.sourceWidth = w;
    cfg.sourceHeight = h;
    cfg.frameRateNumerator = (uint32_t)fps;
    cfg.frameRateDenominator = 1;
    cfg.encMode = (w >= 1920 && h >= 1080 && !s->bit_depth_10) ? 10 : 9;
    cfg.predStructure = 0; // LOW_DELAY_P
    cfg.hierarchicalLevels = 0;
    cfg.baseLayerSwitchMode = 0;
    cfg.latencyMode = 0;
    cfg.intraPeriodLength = (fps > 2) ? (fps - 1) : 1;
    cfg.intraRefreshType = 0; // closed GOP IDR with headers
    cfg.rateControlMode = 1;
    cfg.targetBitRate = (uint32_t)kbps * 1000u;
    cfg.lookAheadDistance = 0;
    cfg.sceneChangeDetection = 0;
    cfg.encoderBitDepth = s->bit_depth_10 ? 10u : 8u;
    cfg.encoderColorFormat = EB_YUV420;
    cfg.profile = s->bit_depth_10 ? 2u : 1u;
    cfg.codeVpsSpsPps = 1;
    cfg.switchThreadsToRtPriority = 0;

    r = s->set_param(s->handle, &cfg);
    if (r != EB_ErrorNone) {
        char msg[128];
        snprintf(msg, sizeof(msg), "EbH265EncSetParameter failed: 0x%x", (unsigned)r);
        set_err(error, msg);
        pico_svt_hevc_close(s);
        return NULL;
    }
    r = s->init_enc(s->handle);
    if (r != EB_ErrorNone) {
        char msg[128];
        snprintf(msg, sizeof(msg), "EbInitEncoder failed: 0x%x", (unsigned)r);
        set_err(error, msg);
        pico_svt_hevc_close(s);
        return NULL;
    }
    return s;
}

typedef void (*pico_svt_hevc_pkt_cb)(const uint8_t *data, size_t len, int64_t pts, void *user);

int pico_svt_hevc_encode_rgbx_cb(
    void *ctx_ptr,
    const uint8_t *src,
    uint32_t src_w,
    uint32_t src_h,
    uint32_t src_stride,
    uint32_t drm_fourcc,
    int idr,
    pico_svt_hevc_pkt_cb cb,
    void *user,
    char *error
) {
    pico_svt_hevc_t *s = (pico_svt_hevc_t *)ctx_ptr;
    if (!s || !s->handle || !src || src_w == 0 || src_h == 0 || src_w > (UINT32_MAX / 4u) || src_stride < src_w * 4u) {
        set_err(error, "invalid SVT-HEVC encode arguments");
        return -1;
    }
    rgbx_to_yuv420(s, src, src_w, src_h, src_stride, drm_fourcc);

    EB_H265_ENC_INPUT in_pic;
    memset(&in_pic, 0, sizeof(in_pic));
    in_pic.luma = s->y;
    in_pic.cb = s->u;
    in_pic.cr = s->v;
    // SVT-HEVC strides are in samples (pixels), even for 10-bit input.
    in_pic.yStride = s->w;
    in_pic.cbStride = s->w >> 1;
    in_pic.crStride = s->w >> 1;

    EB_BUFFERHEADERTYPE in_buf;
    memset(&in_buf, 0, sizeof(in_buf));
    in_buf.nSize = sizeof(in_buf);
    in_buf.pBuffer = (uint8_t *)&in_pic;
    in_buf.nFilledLen = (uint32_t)(s->y_bytes + 2u * s->uv_bytes);
    in_buf.pts = s->next_pts++;
    in_buf.sliceType = idr ? EB_IDR_PICTURE : EB_INVALID_PICTURE;

    EB_ERRORTYPE r = s->send_pic(s->handle, &in_buf);
    if (r != EB_ErrorNone) {
        char msg[128];
        snprintf(msg, sizeof(msg), "EbH265EncSendPicture failed: 0x%x", (unsigned)r);
        set_err(error, msg);
        return -1;
    }

    EB_BUFFERHEADERTYPE *out = NULL;
    r = s->get_pkt(s->handle, &out, 0);
    if (r == EB_NoErrorEmptyQueue) {
        return 0;
    }
    if (r != EB_ErrorNone || !out) {
        char msg[128];
        snprintf(msg, sizeof(msg), "EbH265GetPacket failed: 0x%x", (unsigned)r);
        set_err(error, msg);
        return -1;
    }
    int n = (int)out->nFilledLen;
    if (cb && out->nFilledLen > 0 && out->pBuffer) {
        cb(out->pBuffer, (size_t)out->nFilledLen, out->pts, user);
    }
    if (out->nFlags & EB_BUFFERFLAG_EOS) {
        s->eos_received = 1;
    }
    s->rel_out(&out);
    return n;
}

int pico_svt_hevc_poll_cb(
    void *ctx_ptr,
    pico_svt_hevc_pkt_cb cb,
    void *user,
    char *error
) {
    pico_svt_hevc_t *s = (pico_svt_hevc_t *)ctx_ptr;
    if (!s || !s->handle) return 0;
    EB_BUFFERHEADERTYPE *out = NULL;
    EB_ERRORTYPE r = s->get_pkt(s->handle, &out, 0);
    if (r == EB_NoErrorEmptyQueue) {
        return 0;
    }
    if (r != EB_ErrorNone || !out) {
        char msg[128];
        snprintf(msg, sizeof(msg), "EbH265GetPacket(poll) failed: 0x%x", (unsigned)r);
        set_err(error, msg);
        return -1;
    }
    int n = (int)out->nFilledLen;
    if (cb && out->nFilledLen > 0 && out->pBuffer) {
        cb(out->pBuffer, (size_t)out->nFilledLen, out->pts, user);
    }
    if (out->nFlags & EB_BUFFERFLAG_EOS) {
        s->eos_received = 1;
    }
    s->rel_out(&out);
    return n;
}

int pico_svt_hevc_encode_rgbx(
    void *ctx_ptr,
    const uint8_t *src,
    uint32_t src_w,
    uint32_t src_h,
    uint32_t src_stride,
    uint32_t drm_fourcc,
    int idr,
    const uint8_t **out_data,
    int64_t *out_pts,
    char *error
) {
    pico_svt_hevc_t *s = (pico_svt_hevc_t *)ctx_ptr;
    if (!s || !s->handle || !src || src_w == 0 || src_h == 0 || src_w > (UINT32_MAX / 4u) || src_stride < src_w * 4u) {
        set_err(error, "invalid SVT-HEVC encode arguments");
        return -1;
    }
    rgbx_to_yuv420(s, src, src_w, src_h, src_stride, drm_fourcc);

    EB_H265_ENC_INPUT in_pic;
    memset(&in_pic, 0, sizeof(in_pic));
    in_pic.luma = s->y;
    in_pic.cb = s->u;
    in_pic.cr = s->v;
    // SVT-HEVC strides are in samples (pixels), even for 10-bit input.
    in_pic.yStride = s->w;
    in_pic.cbStride = s->w >> 1;
    in_pic.crStride = s->w >> 1;

    EB_BUFFERHEADERTYPE in_buf;
    memset(&in_buf, 0, sizeof(in_buf));
    in_buf.nSize = sizeof(in_buf);
    in_buf.pBuffer = (uint8_t *)&in_pic;
    in_buf.nFilledLen = (uint32_t)(s->y_bytes + 2u * s->uv_bytes);
    in_buf.pts = s->next_pts++;
    in_buf.sliceType = idr ? EB_IDR_PICTURE : EB_INVALID_PICTURE;

    EB_ERRORTYPE r = s->send_pic(s->handle, &in_buf);
    if (r != EB_ErrorNone) {
        char msg[128];
        snprintf(msg, sizeof(msg), "EbH265EncSendPicture failed: 0x%x", (unsigned)r);
        set_err(error, msg);
        return -1;
    }

    EB_BUFFERHEADERTYPE *out = NULL;
    r = s->get_pkt(s->handle, &out, 0);
    if (r == EB_NoErrorEmptyQueue) {
        return 0;
    }
    if (r != EB_ErrorNone || !out) {
        char msg[128];
        snprintf(msg, sizeof(msg), "EbH265GetPacket failed: 0x%x", (unsigned)r);
        set_err(error, msg);
        return -1;
    }
    int n = copy_packet(s, out, out_data, out_pts, error);
    if (out->nFlags & EB_BUFFERFLAG_EOS) {
        s->eos_received = 1;
    }
    s->rel_out(&out);
    return n;
}

int pico_svt_hevc_flush(void *ctx_ptr, const uint8_t **out_data, int64_t *out_pts, char *error) {
    pico_svt_hevc_t *s = (pico_svt_hevc_t *)ctx_ptr;
    if (!s || !s->handle || s->eos_received) return 0;
    if (!s->eos_sent) {
        EB_BUFFERHEADERTYPE eos;
        memset(&eos, 0, sizeof(eos));
        eos.nSize = sizeof(eos);
        eos.nFlags = EB_BUFFERFLAG_EOS;
        s->send_pic(s->handle, &eos);
        s->eos_sent = 1;
    }
    EB_BUFFERHEADERTYPE *out = NULL;
    EB_ERRORTYPE r = s->get_pkt(s->handle, &out, 1);
    if (r != EB_ErrorNone || !out) {
        s->eos_received = 1;
        return 0;
    }
    uint32_t fl = out->nFlags;
    int n = copy_packet(s, out, out_data, out_pts, error);
    s->rel_out(&out);
    if (fl & EB_BUFFERFLAG_EOS) {
        s->eos_received = 1;
    }
    if (n <= 0) return 0;
    return n;
}
