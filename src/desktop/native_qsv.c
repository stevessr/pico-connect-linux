// Import compositor RGB directly into VA VPP. Its output is the same GPU
// surface that QSV reads; only the compressed AVPacket crosses the CPU ABI.
#include <libavcodec/avcodec.h>
#include <libavutil/hwcontext_vaapi.h>
#include <libavutil/opt.h>
#include <va/va_drmcommon.h>
#include <va/va_vpp.h>
#include <stdint.h>
#include <stdatomic.h>
#include <string.h>
#include <stdlib.h>
#include <stdio.h>
#include <unistd.h>
#include <sys/stat.h>
#include <sys/ioctl.h>
#include <linux/dma-buf.h>

typedef struct {
    AVBufferRef *va, *qsv, *pool;
    AVCodecContext *codec;
    AVPacket *packet;
    AVFrame *cached, *view;
    // One empty header handed back from the encoder to the VPP thread.
    // Outstanding Rust-owned surfaces remain independently freeable.
    _Atomic(AVFrame *) spare;
    VADisplay display;
    VAConfigID config;
    VAContextID context;
#define PICO_QSV_SLOTS 4
    VASurfaceID inputs[PICO_QSV_SLOTS];
    VABufferID pipelines[PICO_QSV_SLOTS];
    VASurfaceID slot_fence_dst[PICO_QSV_SLOTS];
    AVFrame *slot_fence_frame[PICO_QSV_SLOTS];
    VARectangle region;
    VARectangle src_region[PICO_QSV_SLOTS];
    int has_src_region[PICO_QSV_SLOTS];
    unsigned width, height, rotation;
    int64_t pts, last_packet_pts;
} PicoQsv;

void pico_qsv_close(PicoQsv *s) {
    if (!s) return;
    for (int i = 0; i < PICO_QSV_SLOTS; i++) {
        if (s->slot_fence_dst[i] != VA_INVALID_ID) {
            vaSyncSurface(s->display, s->slot_fence_dst[i]);
        }
        av_frame_free(&s->slot_fence_frame[i]);
    }
    av_packet_free(&s->packet);
    av_frame_free(&s->view);
    av_frame_free(&s->cached);
    AVFrame *spare = atomic_load(&s->spare);
    av_frame_free(&spare);
    avcodec_free_context(&s->codec);
    for (int i = 0; i < PICO_QSV_SLOTS; i++) {
        if (s->pipelines[i] != VA_INVALID_ID) vaDestroyBuffer(s->display, s->pipelines[i]);
        if (s->inputs[i] != VA_INVALID_ID) vaDestroySurfaces(s->display, &s->inputs[i], 1);
    }
    if (s->context != VA_INVALID_ID) vaDestroyContext(s->display, s->context);
    if (s->config != VA_INVALID_ID) vaDestroyConfig(s->display, s->config);
    av_buffer_unref(&s->pool);
    av_buffer_unref(&s->qsv);
    av_buffer_unref(&s->va);
    free(s);
}

#define CHECK_AV(x) do { int rc = (x); if (rc < 0) { snprintf(error, 256, "%s: %s", #x, av_err2str(rc)); goto fail; } } while (0)
#define CHECK_VA(x) do { VAStatus rc = (x); if (rc != VA_STATUS_SUCCESS) { snprintf(error, 256, "%s: %s", #x, vaErrorStr(rc)); goto fail; } } while (0)
#define REQUIRE(x) do { if (!(x)) { snprintf(error, 256, "failed: %s", #x); goto fail; } } while (0)

static int supports_low_power(VADisplay dpy, int hevc, int p010) {
    VAProfile profile = hevc
        ? (p010 ? VAProfileHEVCMain10 : VAProfileHEVCMain)
        : VAProfileH264High;
    int max_eps = vaMaxNumEntrypoints(dpy);
    if (max_eps <= 0) return 0;
    VAEntrypoint *eps = calloc((size_t)max_eps, sizeof(*eps));
    if (!eps) return 0;
    int count = 0;
    int ok = 0;
    if (vaQueryConfigEntrypoints(dpy, profile, eps, &count) == VA_STATUS_SUCCESS) {
        for (int i = 0; i < count; i++) {
            if (eps[i] == VAEntrypointEncSliceLP) {
                ok = 1;
                break;
            }
        }
    }
    free(eps);
    return ok;
}

PicoQsv *pico_qsv_open(const char *node, unsigned w, unsigned h, unsigned pad,
                       unsigned rotation, int hevc, int fps, int kbps,
                       int bt601, int full, int p010, int low_power,
                       int tile_cols, char *error) {
    PicoQsv *s = calloc(1, sizeof(*s));
    REQUIRE(s);
    atomic_init(&s->spare, NULL);
    s->config = s->context = VA_INVALID_ID;
    for (int i = 0; i < PICO_QSV_SLOTS; i++) {
        s->inputs[i] = s->slot_fence_dst[i] = VA_INVALID_ID;
        s->pipelines[i] = VA_INVALID_ID;
    }
    REQUIRE(!p010 || hevc);
    s->width = w;
    s->height = h;
    s->rotation = rotation;
    CHECK_AV(av_hwdevice_ctx_create(&s->va, AV_HWDEVICE_TYPE_VAAPI, node, NULL, 0));
    s->display = ((AVVAAPIDeviceContext *)((AVHWDeviceContext *)s->va->data)->hwctx)->display;
    if (low_power && !supports_low_power(s->display, hevc, p010)) {
        snprintf(error, 256, "low_power VA entrypoint unsupported");
        goto fail;
    }
    CHECK_AV(av_hwdevice_ctx_create_derived(&s->qsv, AV_HWDEVICE_TYPE_QSV, s->va, 0));
    CHECK_VA(vaCreateConfig(s->display, VAProfileNone, VAEntrypointVideoProc, NULL, 0, &s->config));
    CHECK_VA(vaCreateContext(s->display, s->config, w + pad, h, VA_PROGRESSIVE, NULL, 0, &s->context));
    VAProcPipelineCaps caps = {0};
    CHECK_VA(vaQueryVideoProcPipelineCaps(s->display, s->context, NULL, 0, &caps));
    REQUIRE(!rotation || (caps.rotation_flags & (1u << rotation)));
    s->pool = av_hwframe_ctx_alloc(s->qsv);
    REQUIRE(s->pool);
    AVHWFramesContext *pool = (AVHWFramesContext *)s->pool->data;
    pool->format = AV_PIX_FMT_QSV;
    pool->sw_format = p010 ? AV_PIX_FMT_P010LE : AV_PIX_FMT_NV12;
    pool->width = FFALIGN(w + pad, 32);
    pool->height = FFALIGN(h, 32);
    pool->initial_pool_size = 12;
    CHECK_AV(av_hwframe_ctx_init(s->pool));
    const AVCodec *enc = avcodec_find_encoder_by_name(hevc ? "hevc_qsv" : "h264_qsv");
    REQUIRE(enc);
    AVCodecContext *c = s->codec = avcodec_alloc_context3(enc);
    s->packet = av_packet_alloc();
    s->view = av_frame_alloc();
    REQUIRE(c && s->packet && s->view);
    for (int i = 0; i < PICO_QSV_SLOTS; ++i) {
        s->slot_fence_frame[i] = av_frame_alloc();
        REQUIRE(s->slot_fence_frame[i]);
    }
    c->hw_frames_ctx = av_buffer_ref(s->pool);
    REQUIRE(c->hw_frames_ctx);
    c->width = w + pad;
    c->height = h;
    c->pix_fmt = AV_PIX_FMT_QSV;
    c->colorspace = bt601 ? AVCOL_SPC_SMPTE170M : AVCOL_SPC_BT709;
    c->color_primaries = AVCOL_PRI_BT709;
    c->color_trc = AVCOL_TRC_BT709;
    c->color_range = full ? AVCOL_RANGE_JPEG : AVCOL_RANGE_MPEG;
    if (p010) CHECK_AV(av_opt_set(c->priv_data, "profile", "main10", 0));
    c->time_base = (AVRational){1, fps};
    c->framerate = (AVRational){fps, 1};
#ifndef PICO_DEFAULT_QSV_RC_MODE
#define PICO_DEFAULT_QSV_RC_MODE "vbr"
#endif
#ifndef PICO_DEFAULT_QSV_ASYNC_DEPTH
#define PICO_DEFAULT_QSV_ASYNC_DEPTH 1
#endif
    const char *rc_env = getenv("PICO_QSV_RC_MODE");
    const char *rc_mode = rc_env ? rc_env : PICO_DEFAULT_QSV_RC_MODE;
    int use_vbr = (strcmp(rc_mode, "cbr") != 0);
    c->bit_rate = (int64_t)kbps * 1000;
    // FFmpeg qsvenc chooses CBR when rc_max_rate == bit_rate (padding static
    // frames to full target bitrate); +1 kbps selects capped VBR with no padding.
    c->rc_max_rate = use_vbr ? (c->bit_rate + 1000) : c->bit_rate;
    // Size the HEVC HRD buffer for dense desktop IDRs so oneVPL CBR does not
    // overflow mid-stream and reject pictures with Invalid FrameType:0.
    int64_t vbv = FFMAX(1000000LL, c->bit_rate * 2 / fps);
    if (hevc) {
        int64_t px_buf = (int64_t)(w + pad) * (int64_t)h * 2;
        vbv = FFMAX(vbv, FFMAX(4000000LL, px_buf));
    }
    c->rc_buffer_size = vbv;
    c->gop_size = fps * 2;
    c->max_b_frames = 0;
    c->refs = 1;
    // HEVC can emit generalized P/B pictures even with max_b_frames=0.
    if (hevc && av_opt_find(c->priv_data, "gpb", NULL, 0, 0))
        CHECK_AV(av_opt_set_int(c->priv_data, "gpb", 0, 0));
    if (low_power) CHECK_AV(av_opt_set_int(c->priv_data, "low_power", 1, 0));
    if (!hevc && low_power && !use_vbr && av_opt_find(c->priv_data, "low_delay_brc", NULL, 0, 0))
        CHECK_AV(av_opt_set_int(c->priv_data, "low_delay_brc", 1, 0));
    if (hevc && tile_cols > 1 && (w + pad) >= (unsigned)tile_cols * 256u
        && av_opt_find(c->priv_data, "tile_cols", NULL, 0, 0))
        CHECK_AV(av_opt_set_int(c->priv_data, "tile_cols", tile_cols, 0));
    s->last_packet_pts = AV_NOPTS_VALUE;
    CHECK_AV(av_opt_set(c->priv_data, "preset", "veryfast", 0));
    {
        const char *ad = getenv("PICO_QSV_ASYNC_DEPTH");
        int depth = ad ? atoi(ad) : PICO_DEFAULT_QSV_ASYNC_DEPTH;
        if (depth < 1) depth = 1;
        if (depth > 4) depth = 4;
        CHECK_AV(av_opt_set_int(c->priv_data, "async_depth", depth, 0));
    }
    if (av_opt_find(c->priv_data, "a53cc", NULL, 0, 0))
        av_opt_set_int(c->priv_data, "a53cc", 0, 0);
    CHECK_AV(av_opt_set_int(c->priv_data, "forced_idr", 1, 0));
    CHECK_AV(avcodec_open2(c, enc, NULL));
    return s;
fail:
    pico_qsv_close(s);
    return NULL;
}

int pico_qsv_sync_slot(PicoQsv *s, int slot, char *error) {
    REQUIRE(slot >= 0 && slot < PICO_QSV_SLOTS);
    if (s->slot_fence_dst[slot] != VA_INVALID_ID) {
        VAStatus rc = vaSyncSurface(s->display, s->slot_fence_dst[slot]);
        s->slot_fence_dst[slot] = VA_INVALID_ID;
        av_frame_unref(s->slot_fence_frame[slot]);
        if (rc != VA_STATUS_SUCCESS) {
            snprintf(error, 256, "vaSyncSurface: %s", vaErrorStr(rc));
            return -1;
        }
    }
    return 0;
fail:
    return -1;
}

static unsigned drm_to_va_fourcc(unsigned drm) {
    if (drm == VA_FOURCC('X','R','2','4')) return VA_FOURCC_BGRX;
    if (drm == VA_FOURCC('A','R','2','4')) return VA_FOURCC_BGRA;
    if (drm == VA_FOURCC('X','B','2','4')) return VA_FOURCC_RGBX;
    if (drm == VA_FOURCC('A','B','2','4')) return VA_FOURCC_RGBA;
    return 0;
}

static int create_pipeline(PicoQsv *s, int slot, char *error) {
    // Only the destination changes per frame (vaBeginPicture). Keep the
    // pointed-to rectangles alive for the full VA parameter buffer lifetime.
    s->region = (VARectangle){0, 0, s->width, s->height};
    VAProcPipelineParameterBuffer p = {0};
    p.surface = s->inputs[slot];
    if (s->has_src_region[slot]) {
        p.surface_region = &s->src_region[slot];
    }
    p.output_region = &s->region;
    p.output_background_color = 0xff000000;
    p.rotation_state = s->rotation;
    p.output_color_standard = s->codec->colorspace == AVCOL_SPC_BT709
        ? VAProcColorStandardBT709 : VAProcColorStandardBT601;
    p.input_color_properties.color_range = VA_SOURCE_RANGE_FULL;
    p.output_color_properties.color_range = s->codec->color_range == AVCOL_RANGE_JPEG
        ? VA_SOURCE_RANGE_FULL : VA_SOURCE_RANGE_REDUCED;
    p.filter_flags = VA_FILTER_SCALING_FAST;
    CHECK_VA(vaCreateBuffer(s->display, s->context, VAProcPipelineParameterBufferType,
                            sizeof(p), 1, &p, &s->pipelines[slot]));
    return 0;
fail:
    return -1;
}

// Import 1..4 DMA-BUF planes (deduplicating objects by st_dev/st_ino) for CCS/DCC or planar formats.
int pico_qsv_bind_slot_planes(PicoQsv *s, int slot, unsigned num_planes,
                              const int fds[4], const unsigned strides[4],
                              const unsigned offsets[4], unsigned w, unsigned h,
                              unsigned drm, uint64_t modifier,
                              unsigned src_x, unsigned src_y, unsigned src_w, unsigned src_h,
                              char *error) {
    REQUIRE(slot >= 0 && slot < PICO_QSV_SLOTS);
    REQUIRE(num_planes >= 1 && num_planes <= 4 && fds && strides && offsets);
    unsigned va_fourcc = drm_to_va_fourcc(drm);
    REQUIRE(va_fourcc != 0);
    if (src_w != 0 || src_h != 0) {
        REQUIRE(src_w >= 4 && src_h >= 4 &&
                src_x <= INT16_MAX && src_y <= INT16_MAX &&
                src_w <= UINT16_MAX && src_h <= UINT16_MAX &&
                src_x + src_w <= w && src_y + src_h <= h);
    }
    if (pico_qsv_sync_slot(s, slot, error) < 0) goto fail;
    if (s->pipelines[slot] != VA_INVALID_ID) {
        CHECK_VA(vaDestroyBuffer(s->display, s->pipelines[slot]));
        s->pipelines[slot] = VA_INVALID_ID;
    }
    if (s->inputs[slot] != VA_INVALID_ID) {
        CHECK_VA(vaDestroySurfaces(s->display, &s->inputs[slot], 1));
        s->inputs[slot] = VA_INVALID_ID;
    }
    VADRMPRIMESurfaceDescriptor d = {0};
    d.fourcc = va_fourcc;
    d.width = w;
    d.height = h;
    d.num_layers = 1;
    d.layers[0].drm_format = drm;
    d.layers[0].num_planes = num_planes;
    struct stat obj_stats[4] = {0};
    uint32_t obj_count = 0;
    for (unsigned p = 0; p < num_planes; p++) {
        REQUIRE(fds[p] >= 0 && strides[p] > 0);
        struct stat st = {0};
        REQUIRE(fstat(fds[p], &st) == 0);
        int obj_idx = -1;
        for (uint32_t j = 0; j < obj_count; j++) {
            if (obj_stats[j].st_dev == st.st_dev && obj_stats[j].st_ino == st.st_ino) {
                obj_idx = (int)j;
                break;
            }
        }
        if (obj_idx < 0) {
            REQUIRE(obj_count < 4);
            obj_idx = (int)obj_count++;
            obj_stats[obj_idx] = st;
            uint64_t min_size = (uint64_t)offsets[p] + (uint64_t)strides[p] * h;
            off_t end = lseek(fds[p], 0, SEEK_END);
            uint64_t size = (end > 0 && (uint64_t)end >= min_size) ? (uint64_t)end : min_size;
            REQUIRE(size <= UINT32_MAX);
            d.objects[obj_idx].fd = fds[p];
            d.objects[obj_idx].size = (uint32_t)size;
            d.objects[obj_idx].drm_format_modifier = modifier;
        }
        d.layers[0].object_index[p] = (uint32_t)obj_idx;
        d.layers[0].offset[p] = offsets[p];
        d.layers[0].pitch[p] = strides[p];
    }
    d.num_objects = obj_count;
    VASurfaceAttrib attrs[] = {
        {VASurfaceAttribMemoryType, VA_SURFACE_ATTRIB_SETTABLE,
         {VAGenericValueTypeInteger, {.i = VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2}}},
        {VASurfaceAttribExternalBufferDescriptor, VA_SURFACE_ATTRIB_SETTABLE,
         {VAGenericValueTypePointer, {.p = &d}}}
    };
    CHECK_VA(vaCreateSurfaces(s->display, VA_RT_FORMAT_RGB32, w, h, &s->inputs[slot], 1, attrs, 2));
    if (src_w != 0 || src_h != 0) {
        s->src_region[slot] = (VARectangle){(int16_t)src_x, (int16_t)src_y,
                                            (uint16_t)src_w, (uint16_t)src_h};
        s->has_src_region[slot] = 1;
    } else {
        s->has_src_region[slot] = 0;
    }
    return create_pipeline(s, slot, error);
fail:
    return -1;
}

// The GBM/Vulkan allocation is stable until a mode change. PRIME imports borrow
// the fd; the VA surface holds its own reference to the underlying object.
int pico_qsv_bind_slot_crop(PicoQsv *s, int slot, int fd, unsigned w, unsigned h,
                            unsigned stride, unsigned drm, uint64_t modifier,
                            unsigned src_x, unsigned src_y, unsigned src_w, unsigned src_h,
                            char *error) {
    int fds[4] = {fd, -1, -1, -1};
    unsigned strides[4] = {stride, 0, 0, 0};
    unsigned offsets[4] = {0, 0, 0, 0};
    return pico_qsv_bind_slot_planes(s, slot, 1, fds, strides, offsets,
                                     w, h, drm, modifier,
                                     src_x, src_y, src_w, src_h, error);
}

// Import a linear NV12 DMA-BUF slice (e.g. one eye from a stacked stereo VkBuffer) into VA VPP.
int pico_qsv_bind_slot_nv12(PicoQsv *s, int slot, int fd, unsigned eye_w, unsigned eye_h,
                            unsigned pitch, unsigned eye_offset, unsigned total_size,
                            char *error) {
    REQUIRE(slot >= 0 && slot < PICO_QSV_SLOTS);
    REQUIRE(fd >= 0 && eye_w >= 4 && eye_h >= 4 && pitch >= eye_w);
    if (pico_qsv_sync_slot(s, slot, error) < 0) goto fail;
    if (s->pipelines[slot] != VA_INVALID_ID) {
        CHECK_VA(vaDestroyBuffer(s->display, s->pipelines[slot]));
        s->pipelines[slot] = VA_INVALID_ID;
    }
    if (s->inputs[slot] != VA_INVALID_ID) {
        CHECK_VA(vaDestroySurfaces(s->display, &s->inputs[slot], 1));
        s->inputs[slot] = VA_INVALID_ID;
    }
    uint64_t min_size = (uint64_t)eye_offset + (uint64_t)pitch * eye_h * 3u / 2u;
    off_t end = lseek(fd, 0, SEEK_END);
    uint64_t size = total_size > min_size ? total_size : min_size;
    if (end > 0 && (uint64_t)end >= min_size) size = (uint64_t)end;
    REQUIRE(size <= UINT32_MAX);
    VADRMPRIMESurfaceDescriptor d = {0};
    d.fourcc = VA_FOURCC_NV12;
    d.width = eye_w;
    d.height = eye_h;
    d.num_objects = 1;
    d.objects[0].fd = fd;
    d.objects[0].size = (uint32_t)size;
    d.objects[0].drm_format_modifier = 0;
    d.num_layers = 1;
    d.layers[0].drm_format = VA_FOURCC('N', 'V', '1', '2');
    d.layers[0].num_planes = 2;
    d.layers[0].object_index[0] = 0;
    d.layers[0].offset[0] = eye_offset;
    d.layers[0].pitch[0] = pitch;
    d.layers[0].object_index[1] = 0;
    d.layers[0].offset[1] = eye_offset + pitch * eye_h;
    d.layers[0].pitch[1] = pitch;
    VASurfaceAttrib attrs[] = {
        {VASurfaceAttribMemoryType, VA_SURFACE_ATTRIB_SETTABLE,
         {VAGenericValueTypeInteger, {.i = VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2}}},
        {VASurfaceAttribExternalBufferDescriptor, VA_SURFACE_ATTRIB_SETTABLE,
         {VAGenericValueTypePointer, {.p = &d}}}
    };
    CHECK_VA(vaCreateSurfaces(s->display, VA_RT_FORMAT_YUV420, eye_w, eye_h, &s->inputs[slot], 1, attrs, 2));
    s->has_src_region[slot] = 0;
    return create_pipeline(s, slot, error);
fail:
    return -1;
}

int pico_qsv_bind_slot(PicoQsv *s, int slot, int fd, unsigned w, unsigned h,
                       unsigned stride, unsigned drm, uint64_t modifier, char *error) {
    return pico_qsv_bind_slot_crop(s, slot, fd, w, h, stride, drm, modifier,
                                   0, 0, 0, 0, error);
}

void *pico_qsv_vpp(PicoQsv *s, int slot, char *error) {
    AVFrame *q = NULL;
    REQUIRE(slot >= 0 && slot < PICO_QSV_SLOTS);
    REQUIRE(s->pipelines[slot] != VA_INVALID_ID);
    // No header may be reused until its previous VPP input is fenced.
    if (s->slot_fence_dst[slot] != VA_INVALID_ID && pico_qsv_sync_slot(s, slot, error) < 0)
        goto fail;
    q = atomic_exchange(&s->spare, NULL);
    if (!q) q = av_frame_alloc();
    REQUIRE(q);
    CHECK_AV(av_hwframe_get_buffer(s->pool, q, 0));
    s->view->format = AV_PIX_FMT_VAAPI;
    CHECK_AV(av_hwframe_map(s->view, q, AV_HWFRAME_MAP_WRITE | AV_HWFRAME_MAP_DIRECT));
    VASurfaceID dst = (VASurfaceID)(uintptr_t)s->view->data[3];
    q->width = s->codec->width;
    q->height = s->codec->height;
    q->colorspace = s->codec->colorspace;
    q->color_range = s->codec->color_range;
    q->color_primaries = s->codec->color_primaries;
    q->color_trc = s->codec->color_trc;
    // Take the independent reference before submitting GPU work. Encoder
    // PTS updates must not race the capture thread releasing its fence.
    CHECK_AV(av_frame_ref(s->slot_fence_frame[slot], q));
    CHECK_VA(vaBeginPicture(s->display, s->context, dst));
    CHECK_VA(vaRenderPicture(s->display, s->context, &s->pipelines[slot], 1));
    CHECK_VA(vaEndPicture(s->display, s->context));
    av_frame_unref(s->view);
    s->slot_fence_dst[slot] = dst;
    return q;
fail:
    av_frame_unref(s->view);
    av_frame_free(&q);
    return NULL;
}

void pico_qsv_surface_free(void *surface) {
    AVFrame *f = surface;
    av_frame_free(&f);
}

int pico_qsv_encode(PicoQsv *s, void *surface, int idr, const uint8_t **data, int64_t *pts, char *error) {
    if (surface) {
        AVFrame *previous = s->cached;
        s->cached = (AVFrame *)surface;
        if (previous) {
            av_frame_unref(previous);
            AVFrame *unused = atomic_exchange(&s->spare, previous);
            av_frame_free(&unused);
        }
    } else {
        // The compositor may already own the RGB buffer. Repeat only the
        // last completed YUV surface, retaining a GPU reference, not pixels.
        REQUIRE(s->cached && s->cached->hw_frames_ctx);
    }
    s->cached->pts = s->pts++;
    s->cached->pict_type = idr ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
    CHECK_AV(avcodec_send_frame(s->codec, s->cached));
    av_packet_unref(s->packet);
    int received = avcodec_receive_packet(s->codec, s->packet);
    if (received == AVERROR(EAGAIN)) return 0;
    CHECK_AV(received);
    // With B frames disabled the PTS must advance in submission order.
    // Do not stamp a stale AU with a newer transport frame index.
    if (s->packet->pts != AV_NOPTS_VALUE) {
        REQUIRE(s->packet->pts > s->last_packet_pts);
        s->last_packet_pts = s->packet->pts;
    }
    *pts = s->packet->pts;
    *data = s->packet->data;
    return s->packet->size;
fail:
    return -1;
}

// SteamVR SHM supplies tightly packed RGB0, not a DMA-BUF. Fence each slot
// before its CPU upload. Keep color conversion and the encode surface on VA.
static int upload_rgb0(PicoQsv *s, int slot, const uint8_t *src, size_t len, char *error) {
    VAImage img = {0};
    int derived = 0;
    const size_t row = (size_t)s->width * 4;
    REQUIRE(src && row && s->height && len == row * s->height);
    if (pico_qsv_sync_slot(s, slot, error) < 0) return -1;
    if (s->inputs[slot] == VA_INVALID_ID) {
        VASurfaceAttrib attr = {VASurfaceAttribPixelFormat, VA_SURFACE_ATTRIB_SETTABLE,
            {VAGenericValueTypeInteger, {.i = VA_FOURCC_RGBX}}};
        CHECK_VA(vaCreateSurfaces(s->display, VA_RT_FORMAT_RGB32, s->width, s->height,
                                  &s->inputs[slot], 1, &attr, 1));
        s->has_src_region[slot] = 0;
        if (create_pipeline(s, slot, error) < 0) return -1;
    }
    CHECK_VA(vaDeriveImage(s->display, s->inputs[slot], &img));
    derived = 1;
    // Intel iHD 26.3+ reports little-endian R,G,B,X surfaces as 'XBGR' (0x52474258).
    REQUIRE((img.format.fourcc == VA_FOURCC_RGBX ||
             img.format.fourcc == VA_FOURCC('X', 'B', 'G', 'R')) &&
            img.num_planes == 1);
    REQUIRE(img.width >= s->width && img.height >= s->height && img.pitches[0] >= row);
    REQUIRE((uint64_t)img.offsets[0] + (uint64_t)(s->height - 1) * img.pitches[0] + row <= img.data_size);
    void *mapped = NULL;
    CHECK_VA(vaMapBuffer(s->display, img.buf, &mapped));
    REQUIRE(mapped);
    uint8_t *dst = (uint8_t *)mapped + img.offsets[0];
    if (img.pitches[0] == row) {
        memcpy(dst, src, row * s->height);
    } else {
        for (unsigned y = 0; y < s->height; y++)
            memcpy(dst + (size_t)y * img.pitches[0], src + (size_t)y * row, row);
    }
    CHECK_VA(vaUnmapBuffer(s->display, img.buf));
    derived = 0;
    CHECK_VA(vaDestroyImage(s->display, img.image_id));
    return 0;
fail:
    if (derived) vaDestroyImage(s->display, img.image_id);
    return -1;
}

// Return one whole AVPacket, or 0 while QSV is buffering. Its PTS identifies
// the input submission, which need not be the one just uploaded.
int pico_qsv_encode_rgb0(PicoQsv *s, const uint8_t *src, size_t len, int idr,
                         const uint8_t **data, int64_t *pts, char *error) {
    int slot = s->pts & (PICO_QSV_SLOTS - 1);
    if (upload_rgb0(s, slot, src, len, error) < 0) return -1;
    void *surface = pico_qsv_vpp(s, slot, error);
    if (!surface) return -1;
    return pico_qsv_encode(s, surface, idr, data, pts, error);
}
