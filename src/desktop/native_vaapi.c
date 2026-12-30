// Direct in-process VA-API DMA-BUF -> VA VPP -> h264_vaapi / hevc_vaapi / av1_vaapi.
// Avoids wf-recorder subprocess piping, supports multi-plane DRM_PRIME_2, rotation,
// padding, 10-bit P010 (HEVC), AV1, VDENC low_power=1, and per-frame forced IDR.
#include <libavcodec/avcodec.h>
#include <libavutil/hwcontext_vaapi.h>
#include <libavutil/opt.h>
#include <va/va_drmcommon.h>
#include <va/va_vpp.h>
#include <pthread.h>
#include <stdint.h>
#include <string.h>
#include <stdlib.h>
#include <stdio.h>
#include <time.h>
#include <unistd.h>
#include <sys/stat.h>

#define PICO_VA_SLOTS 8
#define PICO_VA_OUT_Q 4

typedef struct {
    AVPacket *pkt;
    uint64_t encode_us;
} VaOutItem;

typedef struct {
    AVBufferRef *va, *pool;
    AVCodecContext *codec;
    AVPacket *packet;
    AVFrame *cached;
    AVFrame *work;
    VADisplay display;
    VAConfigID config;
    VAContextID context;
    VASurfaceID inputs[8];
    VABufferID pipelines[8];
    VASurfaceID slot_fence_dst[8];
    AVFrame *slot_fence_frame[8];
    VARectangle region;
    unsigned width, height, rotation;
    int64_t pts, last_packet_pts;

    pthread_t enc_thread;
    pthread_mutex_t enc_mu;
    pthread_cond_t enc_cv;
    int enc_sync_init;
    int enc_started;
    int enc_stop;
    int enc_pending;
    int enc_pending_idr;
    AVFrame *enc_pending_frame;
    VaOutItem enc_out_q[PICO_VA_OUT_Q];
    int enc_out_head;
    int enc_out_count;
    int enc_has_err;
    char enc_err[256];
    uint64_t enc_in_flight;
} PicoVaapi;

static uint64_t va_now_us(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000ULL + (uint64_t)(ts.tv_nsec / 1000L);
}

static void stop_vaapi_worker(PicoVaapi *s) {
    if (!s || !s->enc_started) return;
    pthread_mutex_lock(&s->enc_mu);
    s->enc_stop = 1;
    pthread_cond_broadcast(&s->enc_cv);
    pthread_mutex_unlock(&s->enc_mu);
    pthread_join(s->enc_thread, NULL);
    s->enc_started = 0;
}

void pico_vaapi_close(PicoVaapi *s) {
    if (!s) return;
    stop_vaapi_worker(s);
    for (int i = 0; i < PICO_VA_SLOTS; i++) {
        if (s->slot_fence_dst[i] != VA_INVALID_ID) {
            vaSyncSurface(s->display, s->slot_fence_dst[i]);
        }
        av_frame_free(&s->slot_fence_frame[i]);
    }
    for (int i = 0; i < PICO_VA_OUT_Q; i++) {
        av_packet_free(&s->enc_out_q[i].pkt);
    }
    av_frame_free(&s->enc_pending_frame);
    if (s->enc_sync_init) {
        pthread_cond_destroy(&s->enc_cv);
        pthread_mutex_destroy(&s->enc_mu);
    }
    av_packet_free(&s->packet);
    av_frame_free(&s->cached);
    av_frame_free(&s->work);
    avcodec_free_context(&s->codec);
    for (int i = 0; i < PICO_VA_SLOTS; i++) {
        if (s->pipelines[i] != VA_INVALID_ID) vaDestroyBuffer(s->display, s->pipelines[i]);
        if (s->inputs[i] != VA_INVALID_ID) vaDestroySurfaces(s->display, &s->inputs[i], 1);
    }
    if (s->context != VA_INVALID_ID) vaDestroyContext(s->display, s->context);
    if (s->config != VA_INVALID_ID) vaDestroyConfig(s->display, s->config);
    av_buffer_unref(&s->pool);
    av_buffer_unref(&s->va);
    free(s);
}

#define CHECK_AV(x) do { int rc = (x); if (rc < 0) { snprintf(error, 256, "%s: %s", #x, av_err2str(rc)); goto fail; } } while (0)
#define CHECK_VA(x) do { VAStatus rc = (x); if (rc != VA_STATUS_SUCCESS) { snprintf(error, 256, "%s: %s", #x, vaErrorStr(rc)); goto fail; } } while (0)
#define REQUIRE(x) do { if (!(x)) { snprintf(error, 256, "failed: %s", #x); goto fail; } } while (0)

static int supports_low_power(VADisplay dpy, int codec_id, int p010) {
    VAProfile profile = VAProfileNone;
    if (codec_id == 1) profile = VAProfileH264High;
    else if (codec_id == 2) profile = p010 ? VAProfileHEVCMain10 : VAProfileHEVCMain;
    else if (codec_id == 3) profile = VAProfileAV1Profile0;
    else return 0;
    int max_eps = vaMaxNumEntrypoints(dpy);
    if (max_eps <= 0) return 0;
    VAEntrypoint *eps = calloc((size_t)max_eps, sizeof(*eps));
    if (!eps) return 0;
    int count = 0, ok = 0;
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

static unsigned drm_to_va_fourcc(unsigned drm) {
    if (drm == VA_FOURCC('X','R','2','4')) return VA_FOURCC_BGRX;
    if (drm == VA_FOURCC('A','R','2','4')) return VA_FOURCC_BGRA;
    if (drm == VA_FOURCC('X','B','2','4')) return VA_FOURCC_RGBX;
    if (drm == VA_FOURCC('A','B','2','4')) return VA_FOURCC_RGBA;
    return 0;
}

PicoVaapi *pico_vaapi_open(const char *node, unsigned w, unsigned h, unsigned pad,
                           unsigned rotation, int codec_id, int fps, int kbps,
                           int bt601, int full, int p010, int low_power, char *error) {
    PicoVaapi *s = calloc(1, sizeof(*s));
    REQUIRE(s);
    s->config = s->context = VA_INVALID_ID;
    for (int i = 0; i < PICO_VA_SLOTS; i++) {
        s->inputs[i] = s->slot_fence_dst[i] = VA_INVALID_ID;
        s->pipelines[i] = VA_INVALID_ID;
    }
    REQUIRE(codec_id >= 1 && codec_id <= 3);
    REQUIRE(!p010 || codec_id == 2);
    s->width = w;
    s->height = h;
    s->rotation = rotation;
    CHECK_AV(av_hwdevice_ctx_create(&s->va, AV_HWDEVICE_TYPE_VAAPI, node, NULL, 0));
    s->display = ((AVVAAPIDeviceContext *)((AVHWDeviceContext *)s->va->data)->hwctx)->display;
    if (low_power && !supports_low_power(s->display, codec_id, p010)) {
        snprintf(error, 256, "low_power VA entrypoint unsupported");
        goto fail;
    }
    CHECK_VA(vaCreateConfig(s->display, VAProfileNone, VAEntrypointVideoProc, NULL, 0, &s->config));
    CHECK_VA(vaCreateContext(s->display, s->config, w + pad, h, VA_PROGRESSIVE, NULL, 0, &s->context));
    VAProcPipelineCaps caps = {0};
    CHECK_VA(vaQueryVideoProcPipelineCaps(s->display, s->context, NULL, 0, &caps));
    REQUIRE(!rotation || (caps.rotation_flags & (1u << rotation)));

    s->pool = av_hwframe_ctx_alloc(s->va);
    REQUIRE(s->pool);
    AVHWFramesContext *pool = (AVHWFramesContext *)s->pool->data;
    pool->format = AV_PIX_FMT_VAAPI;
    pool->sw_format = p010 ? AV_PIX_FMT_P010LE : AV_PIX_FMT_NV12;
    pool->width = FFALIGN(w + pad, 32);
    pool->height = FFALIGN(h, 32);
    pool->initial_pool_size = 12;
    CHECK_AV(av_hwframe_ctx_init(s->pool));

    const char *enc_name = codec_id == 3 ? "av1_vaapi" : (codec_id == 2 ? "hevc_vaapi" : "h264_vaapi");
    const AVCodec *enc = avcodec_find_encoder_by_name(enc_name);
    REQUIRE(enc);
    AVCodecContext *c = s->codec = avcodec_alloc_context3(enc);
    s->packet = av_packet_alloc();
    s->enc_pending_frame = av_frame_alloc();
    s->cached = av_frame_alloc();
    s->work = av_frame_alloc();
    REQUIRE(c && s->packet && s->enc_pending_frame && s->cached && s->work);
    for (int i = 0; i < PICO_VA_OUT_Q; i++) {
        s->enc_out_q[i].pkt = av_packet_alloc();
        REQUIRE(s->enc_out_q[i].pkt);
    }
    REQUIRE(pthread_mutex_init(&s->enc_mu, NULL) == 0);
    if (pthread_cond_init(&s->enc_cv, NULL) != 0) {
        pthread_mutex_destroy(&s->enc_mu);
        snprintf(error, 256, "pthread_cond_init failed");
        goto fail;
    }
    s->enc_sync_init = 1;
    for (int i = 0; i < PICO_VA_SLOTS; i++) {
        s->slot_fence_frame[i] = av_frame_alloc();
        REQUIRE(s->slot_fence_frame[i]);
    }
    c->hw_frames_ctx = av_buffer_ref(s->pool);
    REQUIRE(c->hw_frames_ctx);
    c->width = w + pad;
    c->height = h;
    c->pix_fmt = AV_PIX_FMT_VAAPI;
    c->colorspace = bt601 ? AVCOL_SPC_SMPTE170M : AVCOL_SPC_BT709;
    c->color_primaries = AVCOL_PRI_BT709;
    c->color_trc = AVCOL_TRC_BT709;
    c->color_range = full ? AVCOL_RANGE_JPEG : AVCOL_RANGE_MPEG;
    if (p010) CHECK_AV(av_opt_set(c->priv_data, "profile", "main10", 0));
    c->time_base = (AVRational){1, fps};
    c->framerate = (AVRational){fps, 1};
    c->bit_rate = c->rc_max_rate = (int64_t)kbps * 1000;
    c->rc_buffer_size = FFMAX(1000000LL, c->bit_rate * 2 / fps);
    c->gop_size = fps * 2;
    c->max_b_frames = 0;
    c->refs = 1;
    if (low_power && codec_id != 3 && av_opt_find(c->priv_data, "low_power", NULL, 0, 0))
        CHECK_AV(av_opt_set_int(c->priv_data, "low_power", 1, 0));
#ifndef PICO_DEFAULT_VAAPI_RC_MODE
#define PICO_DEFAULT_VAAPI_RC_MODE "VBR"
#endif
#ifndef PICO_DEFAULT_VAAPI_COMPRESSION_LEVEL
#define PICO_DEFAULT_VAAPI_COMPRESSION_LEVEL 7
#endif
#ifndef PICO_DEFAULT_VAAPI_ASYNC_DEPTH
#define PICO_DEFAULT_VAAPI_ASYNC_DEPTH 1
#endif
    if (av_opt_find(c->priv_data, "rc_mode", NULL, 0, 0)) {
        // Capped VBR matches CBR peak bitrate on motion while avoiding ~20 Mbps
        // of CBR zero-byte padding on static/low-complexity desktop frames.
        const char *rc = getenv("PICO_VAAPI_RC_MODE");
        if (!rc || (strcmp(rc, "CBR") != 0 && strcmp(rc, "VBR") != 0)) {
            rc = PICO_DEFAULT_VAAPI_RC_MODE;
        }
        av_opt_set(c->priv_data, "rc_mode", rc, 0);
    }
    // Match oneVPL MFX_TARGETUSAGE_BEST_SPEED / QSV preset=veryfast (Intel iHD: higher = faster).
    if (c->compression_level == FF_COMPRESSION_DEFAULT) {
        const char *cl = getenv("PICO_VAAPI_COMPRESSION_LEVEL");
        int level = cl ? atoi(cl) : PICO_DEFAULT_VAAPI_COMPRESSION_LEVEL;
        if (level < 1) level = 1;
        if (level > 7) level = 7;
        c->compression_level = level;
    }
    if (av_opt_find(c->priv_data, "async_depth", NULL, 0, 0)) {
        const char *ad = getenv("PICO_VAAPI_ASYNC_DEPTH");
        int depth = ad ? atoi(ad) : PICO_DEFAULT_VAAPI_ASYNC_DEPTH;
        if (depth < 1) depth = 1;
        if (depth > 4) depth = 4;
        av_opt_set_int(c->priv_data, "async_depth", depth, 0);
    }
    s->last_packet_pts = AV_NOPTS_VALUE;
    CHECK_AV(avcodec_open2(c, enc, NULL));
    return s;
fail:
    pico_vaapi_close(s);
    return NULL;
}

int pico_vaapi_sync_slot(PicoVaapi *s, int slot, char *error) {
    REQUIRE(s && slot >= 0 && slot < PICO_VA_SLOTS);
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

int pico_vaapi_bind_slot_planes(PicoVaapi *s, int slot, unsigned num_planes,
                                const int fds[4], const unsigned strides[4],
                                const unsigned offsets[4], unsigned w, unsigned h,
                                unsigned drm, uint64_t modifier, char *error) {
    REQUIRE(s && slot >= 0 && slot < PICO_VA_SLOTS);
    REQUIRE(num_planes >= 1 && num_planes <= 4 && fds && strides && offsets);
    unsigned va_fourcc = drm_to_va_fourcc(drm);
    REQUIRE(va_fourcc != 0);
    if (pico_vaapi_sync_slot(s, slot, error) < 0) goto fail;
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
    s->region = (VARectangle){0, 0, (uint16_t)s->width, (uint16_t)s->height};
    VAProcPipelineParameterBuffer p = {0};
    p.surface = s->inputs[slot];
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

int pico_vaapi_vpp_slot(PicoVaapi *s, int slot, char *error) {
    REQUIRE(s && slot >= 0 && slot < PICO_VA_SLOTS && s->pipelines[slot] != VA_INVALID_ID);
    if (s->slot_fence_dst[slot] != VA_INVALID_ID && pico_vaapi_sync_slot(s, slot, error) < 0) {
        goto fail;
    }
    av_frame_unref(s->work);
    CHECK_AV(av_hwframe_get_buffer(s->pool, s->work, 0));
    VASurfaceID dst = (VASurfaceID)(uintptr_t)s->work->data[3];
    CHECK_VA(vaBeginPicture(s->display, s->context, dst));
    CHECK_VA(vaRenderPicture(s->display, s->context, &s->pipelines[slot], 1));
    CHECK_VA(vaEndPicture(s->display, s->context));
    s->work->width = s->codec->width;
    s->work->height = s->codec->height;
    s->work->colorspace = s->codec->colorspace;
    s->work->color_range = s->codec->color_range;
    s->work->color_primaries = s->codec->color_primaries;
    s->work->color_trc = s->codec->color_trc;
    av_frame_unref(s->slot_fence_frame[slot]);
    CHECK_AV(av_frame_ref(s->slot_fence_frame[slot], s->work));
    s->slot_fence_dst[slot] = dst;
    AVFrame *prev = s->cached;
    s->cached = s->work;
    s->work = prev;
    av_frame_unref(s->work);
    return 0;
fail:
    av_frame_unref(s->work);
    return -1;
}

int pico_vaapi_encode_slot(PicoVaapi *s, int slot, int idr,
                           const uint8_t **data, int64_t *pts, char *error) {
    REQUIRE(s);
    REQUIRE(!s->enc_started);
    if (slot >= 0) {
        if (pico_vaapi_vpp_slot(s, slot, error) < 0) return -1;
    } else {
        REQUIRE(s->cached && s->cached->hw_frames_ctx);
    }
    s->cached->pts = s->pts++;
    s->cached->pict_type = idr ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
    CHECK_AV(avcodec_send_frame(s->codec, s->cached));
    av_packet_unref(s->packet);
    int received = avcodec_receive_packet(s->codec, s->packet);
    if (received == AVERROR(EAGAIN)) return 0;
    CHECK_AV(received);
    if (s->packet->pts != AV_NOPTS_VALUE) {
        REQUIRE(s->packet->pts > s->last_packet_pts);
        s->last_packet_pts = s->packet->pts;
    }
    *pts = s->packet->pts;
    *data = s->packet->data;
    return s->packet->size;
fail:
    av_frame_unref(s->work);
    return -1;
}

static void *vaapi_encode_worker(void *arg) {
    PicoVaapi *s = (PicoVaapi *)arg;
    AVFrame *local = av_frame_alloc();
    AVPacket *pkt = av_packet_alloc();
    if (!local || !pkt) {
        av_frame_free(&local);
        av_packet_free(&pkt);
        pthread_mutex_lock(&s->enc_mu);
        s->enc_has_err = 1;
        snprintf(s->enc_err, sizeof(s->enc_err), "VA-API worker alloc failed");
        pthread_cond_broadcast(&s->enc_cv);
        pthread_mutex_unlock(&s->enc_mu);
        return NULL;
    }
    for (;;) {
        pthread_mutex_lock(&s->enc_mu);
        while (!s->enc_stop && (!s->enc_pending || s->enc_out_count >= PICO_VA_OUT_Q)) {
            pthread_cond_wait(&s->enc_cv, &s->enc_mu);
        }
        if (s->enc_stop && !s->enc_pending) {
            pthread_mutex_unlock(&s->enc_mu);
            break;
        }
        if (s->enc_out_count >= PICO_VA_OUT_Q) {
            pthread_mutex_unlock(&s->enc_mu);
            continue;
        }
        av_frame_unref(local);
        av_frame_move_ref(local, s->enc_pending_frame);
        int idr = s->enc_pending_idr;
        s->enc_pending = 0;
        s->enc_in_flight = 1;
        pthread_cond_broadcast(&s->enc_cv);
        pthread_mutex_unlock(&s->enc_mu);

        uint64_t t0 = va_now_us();
        local->pts = s->pts++;
        local->pict_type = idr ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
        int rc = avcodec_send_frame(s->codec, local);
        av_frame_unref(local);
        if (rc < 0) {
            pthread_mutex_lock(&s->enc_mu);
            s->enc_in_flight = 0;
            s->enc_has_err = 1;
            snprintf(s->enc_err, sizeof(s->enc_err), "avcodec_send_frame: %s", av_err2str(rc));
            pthread_cond_broadcast(&s->enc_cv);
            pthread_mutex_unlock(&s->enc_mu);
            break;
        }
        av_packet_unref(pkt);
        rc = avcodec_receive_packet(s->codec, pkt);
        uint64_t dt = va_now_us() - t0;
        if (dt == 0) dt = 1;
        if (rc == AVERROR(EAGAIN)) {
            pthread_mutex_lock(&s->enc_mu);
            s->enc_in_flight = 0;
            pthread_cond_broadcast(&s->enc_cv);
            pthread_mutex_unlock(&s->enc_mu);
            continue;
        }
        if (rc < 0) {
            pthread_mutex_lock(&s->enc_mu);
            s->enc_in_flight = 0;
            s->enc_has_err = 1;
            snprintf(s->enc_err, sizeof(s->enc_err), "avcodec_receive_packet: %s", av_err2str(rc));
            pthread_cond_broadcast(&s->enc_cv);
            pthread_mutex_unlock(&s->enc_mu);
            break;
        }
        if (pkt->pts != AV_NOPTS_VALUE && pkt->pts <= s->last_packet_pts) {
            pthread_mutex_lock(&s->enc_mu);
            s->enc_in_flight = 0;
            s->enc_has_err = 1;
            snprintf(s->enc_err, sizeof(s->enc_err), "non-monotonic VA-API pts");
            pthread_cond_broadcast(&s->enc_cv);
            pthread_mutex_unlock(&s->enc_mu);
            break;
        }
        if (pkt->pts != AV_NOPTS_VALUE) s->last_packet_pts = pkt->pts;

        pthread_mutex_lock(&s->enc_mu);
        int tail = (s->enc_out_head + s->enc_out_count) % PICO_VA_OUT_Q;
        av_packet_unref(s->enc_out_q[tail].pkt);
        av_packet_move_ref(s->enc_out_q[tail].pkt, pkt);
        s->enc_out_q[tail].encode_us = dt;
        s->enc_out_count++;
        s->enc_in_flight = 0;
        pthread_cond_broadcast(&s->enc_cv);
        pthread_mutex_unlock(&s->enc_mu);
    }
    av_packet_free(&pkt);
    av_frame_free(&local);
    return NULL;
}

int pico_vaapi_submit_cached(PicoVaapi *s, int idr, char *error) {
    REQUIRE(s && s->cached && s->cached->hw_frames_ctx);
    if (!s->enc_started) {
        if (pthread_create(&s->enc_thread, NULL, vaapi_encode_worker, s) != 0) {
            snprintf(error, 256, "pthread_create(vaapi worker) failed");
            return -1;
        }
        s->enc_started = 1;
    }
    pthread_mutex_lock(&s->enc_mu);
    while (s->enc_pending && s->enc_out_count < PICO_VA_OUT_Q && !s->enc_has_err) {
        pthread_cond_wait(&s->enc_cv, &s->enc_mu);
    }
    if (s->enc_has_err) {
        snprintf(error, 256, "%s", s->enc_err);
        pthread_mutex_unlock(&s->enc_mu);
        return -1;
    }
    if (s->enc_pending) {
        // Output queue is full; caller must poll before submitting again.
        pthread_mutex_unlock(&s->enc_mu);
        return 1;
    }
    av_frame_unref(s->enc_pending_frame);
    int rc = av_frame_ref(s->enc_pending_frame, s->cached);
    if (rc < 0) {
        pthread_mutex_unlock(&s->enc_mu);
        snprintf(error, 256, "av_frame_ref: %s", av_err2str(rc));
        return -1;
    }
    s->enc_pending_idr = idr;
    s->enc_pending = 1;
    pthread_cond_signal(&s->enc_cv);
    pthread_mutex_unlock(&s->enc_mu);
    return 0;
fail:
    return -1;
}

int pico_vaapi_poll_packet(PicoVaapi *s, int wait, const uint8_t **data,
                           int64_t *pts, uint64_t *encode_us, char *error) {
    REQUIRE(s);
    if (!s->enc_started) return 0;
    pthread_mutex_lock(&s->enc_mu);
    if (wait) {
        while (s->enc_out_count == 0 && !s->enc_has_err && (s->enc_pending || s->enc_in_flight)) {
            pthread_cond_wait(&s->enc_cv, &s->enc_mu);
        }
    }
    if (s->enc_has_err) {
        snprintf(error, 256, "%s", s->enc_err);
        pthread_mutex_unlock(&s->enc_mu);
        return -1;
    }
    if (s->enc_out_count == 0) {
        pthread_mutex_unlock(&s->enc_mu);
        return 0;
    }
    av_packet_unref(s->packet);
    av_packet_move_ref(s->packet, s->enc_out_q[s->enc_out_head].pkt);
    uint64_t dt = s->enc_out_q[s->enc_out_head].encode_us;
    s->enc_out_head = (s->enc_out_head + 1) % PICO_VA_OUT_Q;
    s->enc_out_count--;
    pthread_cond_signal(&s->enc_cv);
    pthread_mutex_unlock(&s->enc_mu);
    *pts = s->packet->pts;
    *data = s->packet->data;
    if (encode_us) *encode_us = dt;
    return s->packet->size;
fail:
    return -1;
}
