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

// Convert packed RGBX/BGRX to BT.709 limited-range YUV420p (8-bit or 10-bit).
static void rgbx_to_yuv420(
    pico_svt_hevc_t *s,
    const uint8_t *src,
    uint32_t src_w,
    uint32_t src_h,
    uint32_t src_stride,
    uint32_t drm_fourcc
) {
    // XR24 (0x34325258) / AR24 (0x34325241) store [B, G, R, X] in little-endian.
    // XB24 (0x34324258) / AB24 (0x34324241) / 0 (rgb0) store [R, G, B, X].
    const int is_bgr = (drm_fourcc == 0x34325258u || drm_fourcc == 0x34325241u);
    const uint32_t ri = is_bgr ? 2u : 0u;
    const uint32_t gi = 1u;
    const uint32_t bi = is_bgr ? 0u : 2u;
    const uint32_t w = s->w;
    const uint32_t h = s->h;
    const uint32_t cw = w >> 1;

    if (!s->bit_depth_10) {
        uint8_t *y_dst = s->y;
        uint8_t *u_dst = s->u;
        uint8_t *v_dst = s->v;
        for (uint32_t dy = 0; dy < h; dy++) {
            uint32_t sy = (src_h == h) ? dy : (uint32_t)((uint64_t)dy * src_h / h);
            const uint8_t *row = src + (size_t)sy * src_stride;
            uint8_t *yrow = y_dst + (size_t)dy * w;
            int chroma_row = (dy & 1u) == 0u;
            uint8_t *urow = u_dst + (size_t)(dy >> 1) * cw;
            uint8_t *vrow = v_dst + (size_t)(dy >> 1) * cw;
            for (uint32_t dx = 0; dx < w; dx++) {
                uint32_t sx = (src_w == w) ? dx : (uint32_t)((uint64_t)dx * src_w / w);
                const uint8_t *px = row + (size_t)sx * 4u;
                int r = px[ri], g = px[gi], b = px[bi];
                yrow[dx] = clamp_u8(((47 * r + 157 * g + 16 * b + 128) >> 8) + 16);
                if (chroma_row && (dx & 1u) == 0u) {
                    urow[dx >> 1] = clamp_u8(((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128);
                    vrow[dx >> 1] = clamp_u8(((112 * r - 102 * g - 10 * b + 128) >> 8) + 128);
                }
            }
        }
    } else {
        uint16_t *y_dst = (uint16_t *)s->y;
        uint16_t *u_dst = (uint16_t *)s->u;
        uint16_t *v_dst = (uint16_t *)s->v;
        for (uint32_t dy = 0; dy < h; dy++) {
            uint32_t sy = (src_h == h) ? dy : (uint32_t)((uint64_t)dy * src_h / h);
            const uint8_t *row = src + (size_t)sy * src_stride;
            uint16_t *yrow = y_dst + (size_t)dy * w;
            int chroma_row = (dy & 1u) == 0u;
            uint16_t *urow = u_dst + (size_t)(dy >> 1) * cw;
            uint16_t *vrow = v_dst + (size_t)(dy >> 1) * cw;
            for (uint32_t dx = 0; dx < w; dx++) {
                uint32_t sx = (src_w == w) ? dx : (uint32_t)((uint64_t)dx * src_w / w);
                const uint8_t *px = row + (size_t)sx * 4u;
                int r = px[ri], g = px[gi], b = px[bi];
                int y8 = ((47 * r + 157 * g + 16 * b + 128) >> 8) + 16;
                yrow[dx] = clamp_u10(y8 << 2);
                if (chroma_row && (dx & 1u) == 0u) {
                    int u8 = ((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128;
                    int v8 = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
                    urow[dx >> 1] = clamp_u10(u8 << 2);
                    vrow[dx >> 1] = clamp_u10(v8 << 2);
                }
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
    if (!s->y || !s->u || !s->v) {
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
    if (!s || !s->handle || !src || src_w == 0 || src_h == 0 || src_stride < src_w * 4u) {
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
