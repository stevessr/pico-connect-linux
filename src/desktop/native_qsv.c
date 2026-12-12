// Import compositor RGB directly into VA VPP. Its output is the same GPU
// surface that QSV reads; only the compressed AVPacket crosses the CPU ABI.
#include <libavcodec/avcodec.h>
#include <libavutil/hwcontext_vaapi.h>
#include <libavutil/opt.h>
#include <va/va_drmcommon.h>
#include <va/va_vpp.h>
#include <stdlib.h>
#include <stdio.h>

typedef struct {
    AVBufferRef *va, *qsv, *pool;
    AVCodecContext *codec;
    AVPacket *packet;
    AVFrame *cached, *view;
    VADisplay display;
    VAConfigID config;
    VAContextID context;
    VASurfaceID input;
    VABufferID pipeline;
    VARectangle region;
    unsigned width, height, rotation;
    int64_t pts, last_packet_pts;
} PicoQsv;

void pico_qsv_close(PicoQsv *s) {
    if (!s) return;
    av_packet_free(&s->packet);
    av_frame_free(&s->view);
    av_frame_free(&s->cached);
    avcodec_free_context(&s->codec);
    if (s->pipeline != VA_INVALID_ID) vaDestroyBuffer(s->display, s->pipeline);
    if (s->context != VA_INVALID_ID) vaDestroyContext(s->display, s->context);
    if (s->config != VA_INVALID_ID) vaDestroyConfig(s->display, s->config);
    if (s->input != VA_INVALID_ID) vaDestroySurfaces(s->display, &s->input, 1);
    av_buffer_unref(&s->pool);
    av_buffer_unref(&s->qsv);
    av_buffer_unref(&s->va);
    free(s);
}

#define CHECK_AV(x) do { int rc = (x); if (rc < 0) { snprintf(error, 256, "%s: %s", #x, av_err2str(rc)); goto fail; } } while (0)
#define CHECK_VA(x) do { VAStatus rc = (x); if (rc != VA_STATUS_SUCCESS) { snprintf(error, 256, "%s: %s", #x, vaErrorStr(rc)); goto fail; } } while (0)
#define REQUIRE(x) do { if (!(x)) { snprintf(error, 256, "failed: %s", #x); goto fail; } } while (0)

PicoQsv *pico_qsv_open(const char *node, unsigned w, unsigned h, unsigned pad,
                       unsigned rotation, int hevc, int fps, int kbps,
                       int bt601, int full, int p010, int low_power, char *error) {
    PicoQsv *s = calloc(1, sizeof(*s));
    REQUIRE(s);
    s->config = s->context = s->input = s->pipeline = VA_INVALID_ID;
    REQUIRE(!p010 || hevc);
    s->width = w;
    s->height = h;
    s->rotation = rotation;
    CHECK_AV(av_hwdevice_ctx_create(&s->va, AV_HWDEVICE_TYPE_VAAPI, node, NULL, 0));
    s->display = ((AVVAAPIDeviceContext *)((AVHWDeviceContext *)s->va->data)->hwctx)->display;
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
    pool->initial_pool_size = 8;
    CHECK_AV(av_hwframe_ctx_init(s->pool));
    const AVCodec *enc = avcodec_find_encoder_by_name(hevc ? "hevc_qsv" : "h264_qsv");
    REQUIRE(enc);
    AVCodecContext *c = s->codec = avcodec_alloc_context3(enc);
    s->packet = av_packet_alloc();
    s->cached = av_frame_alloc();
    s->view = av_frame_alloc();
    REQUIRE(c && s->packet && s->cached && s->view);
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
    c->bit_rate = c->rc_max_rate = (int64_t)kbps * 1000;
    c->rc_buffer_size = FFMAX(1000000, c->bit_rate * 2 / fps);
    c->gop_size = fps;
    c->max_b_frames = 0;
    c->refs = 1;
    // HEVC can emit generalized P/B pictures even with max_b_frames=0.
    if (hevc && av_opt_find(c->priv_data, "gpb", NULL, 0, 0))
        CHECK_AV(av_opt_set_int(c->priv_data, "gpb", 0, 0));
    if (low_power) CHECK_AV(av_opt_set_int(c->priv_data, "low_power", 1, 0));
    s->last_packet_pts = AV_NOPTS_VALUE;
    CHECK_AV(av_opt_set(c->priv_data, "preset", "veryfast", 0));
    CHECK_AV(av_opt_set_int(c->priv_data, "async_depth", 1, 0));
    CHECK_AV(av_opt_set_int(c->priv_data, "forced_idr", 1, 0));
    CHECK_AV(avcodec_open2(c, enc, NULL));
    return s;
fail:
    pico_qsv_close(s);
    return NULL;
}

// The GBM allocation is stable until a mode change. PRIME imports borrow
// the fd; the VA surface holds its own reference to the underlying object.
int pico_qsv_bind(PicoQsv *s, int fd, unsigned w, unsigned h, unsigned stride,
                  unsigned drm, char *error) {
    if (s->pipeline != VA_INVALID_ID) {
        CHECK_VA(vaDestroyBuffer(s->display, s->pipeline));
        s->pipeline = VA_INVALID_ID;
    }
    if (s->input != VA_INVALID_ID) {
        CHECK_VA(vaDestroySurfaces(s->display, &s->input, 1));
        s->input = VA_INVALID_ID;
    }
    VADRMPRIMESurfaceDescriptor d = {0};
    d.fourcc = drm == VA_FOURCC('X','R','2','4') ? VA_FOURCC_BGRX : VA_FOURCC_BGRA;
    d.width = w;
    d.height = h;
    d.num_objects = d.num_layers = 1;
    d.objects[0].fd = fd;
    d.objects[0].size = stride * h;
    d.objects[0].drm_format_modifier = 0;
    d.layers[0].drm_format = drm;
    d.layers[0].num_planes = 1;
    d.layers[0].pitch[0] = stride;
    VASurfaceAttrib attrs[] = {
        {VASurfaceAttribMemoryType, VA_SURFACE_ATTRIB_SETTABLE,
         {VAGenericValueTypeInteger, {.i = VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2}}},
        {VASurfaceAttribExternalBufferDescriptor, VA_SURFACE_ATTRIB_SETTABLE,
         {VAGenericValueTypePointer, {.p = &d}}}
    };
    CHECK_VA(vaCreateSurfaces(s->display, VA_RT_FORMAT_RGB32, w, h, &s->input, 1, attrs, 2));
    // Only the destination changes per frame (vaBeginPicture). Keep the
    // pointed-to rectangle alive for the full VA parameter buffer lifetime.
    s->region = (VARectangle){0, 0, s->width, s->height};
    VAProcPipelineParameterBuffer p = {0};
    p.surface = s->input;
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
                            sizeof(p), 1, &p, &s->pipeline));
    return 0;
fail:
    return -1;
}

int pico_qsv_frame(PicoQsv *s, int fresh, int idr, const uint8_t **data, char *error) {
    // Reuse both descriptors. send_frame retains its own references; the
    // cached QSV surface remains valid during idle heartbeats and IDRs.
    AVFrame *va = s->view, *q = s->cached;
    int result = -1;
    if (!fresh) {
        // The compositor may already own the RGB buffer. Repeat only the
        // last completed YUV surface, retaining a GPU reference, not pixels.
        REQUIRE(q->hw_frames_ctx);
        goto submit;
    }
    REQUIRE(s->pipeline != VA_INVALID_ID);
    av_frame_unref(q);
    CHECK_AV(av_hwframe_get_buffer(s->pool, q, 0));
    va->format = AV_PIX_FMT_VAAPI;
    CHECK_AV(av_hwframe_map(va, q, AV_HWFRAME_MAP_WRITE | AV_HWFRAME_MAP_DIRECT));
    VASurfaceID dst = (VASurfaceID)(uintptr_t)va->data[3];
    CHECK_VA(vaBeginPicture(s->display, s->context, dst));
    CHECK_VA(vaRenderPicture(s->display, s->context, &s->pipeline, 1));
    CHECK_VA(vaEndPicture(s->display, s->context));
    // Fence before the compositor is allowed to reuse its single RGB buffer.
    CHECK_VA(vaSyncSurface(s->display, dst));
    q->width = s->codec->width;
    q->height = s->codec->height;
submit:
    q->colorspace = s->codec->colorspace;
    q->color_range = s->codec->color_range;
    q->color_primaries = s->codec->color_primaries;
    q->color_trc = s->codec->color_trc;
    q->pts = s->pts++;
    q->pict_type = idr ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
    CHECK_AV(avcodec_send_frame(s->codec, q));
    av_packet_unref(s->packet);
    int received = avcodec_receive_packet(s->codec, s->packet);
    if (received == AVERROR(EAGAIN)) { result = 0; goto fail; }
    CHECK_AV(received);
    // With B frames disabled the PTS must advance in submission order.
    // Do not stamp a stale AU with a newer transport frame index.
    if (s->packet->pts != AV_NOPTS_VALUE) {
        REQUIRE(s->packet->pts > s->last_packet_pts);
        s->last_packet_pts = s->packet->pts;
    }
    *data = s->packet->data;
    result = s->packet->size;
fail:
    av_frame_unref(va);
    return result;
}
