// Direct in-process DMA-BUF -> Vulkan (AV_PIX_FMT_DRM_PRIME -> hwmap=vulkan -> scale_vulkan)
// -> h264_vulkan / hevc_vulkan / av1_vulkan. Zero CPU pixel readback!
#include <libavcodec/avcodec.h>
#include <libavfilter/avfilter.h>
#include <libavfilter/buffersink.h>
#include <libavfilter/buffersrc.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_drm.h>
#include <libavutil/hwcontext_vulkan.h>
#include <libavutil/opt.h>
#include <libavutil/pixdesc.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/stat.h>

typedef struct {
    AVBufferRef *vk_dev;
    AVBufferRef *drm_dev;
    AVBufferRef *drm_frames;
    AVBufferRef *vk_in_frames;
    AVCodecContext *codec;
    AVFilterGraph *graph;
    AVFilterContext *src_ctx;
    AVFilterContext *sink_ctx;
    AVPacket *packet;
    AVFrame *drm_frame;
    AVFrame *vk_in_frame;
    AVFrame *vk_frame;
    AVFrame *cached;
    unsigned dst_w, dst_h, pad, rotation;
    int codec_id, fps, p010;
    int graph_w, graph_h;
    uint32_t graph_drm;
    int64_t pts, last_packet_pts;
} PicoVkVideo;

#define CHECK_AV(x) do { int rc = (x); if (rc < 0) { snprintf(error, 256, "%s: %s", #x, av_err2str(rc)); goto fail; } } while (0)
#define REQUIRE(x) do { if (!(x)) { snprintf(error, 256, "failed: %s", #x); goto fail; } } while (0)

static enum AVPixelFormat drm_to_sw_pixfmt(uint32_t drm) {
    // Match 4-byte DRM fourcc values (XR24/AR24/XB24/AB24).
    const uint32_t XR24 = ('X') | ('R' << 8) | ('2' << 16) | ('4' << 24);
    const uint32_t AR24 = ('A') | ('R' << 8) | ('2' << 16) | ('4' << 24);
    const uint32_t XB24 = ('X') | ('B' << 8) | ('2' << 16) | ('4' << 24);
    const uint32_t AB24 = ('A') | ('B' << 8) | ('2' << 16) | ('4' << 24);
    if (drm == XR24) return AV_PIX_FMT_BGR0;
    if (drm == AR24) return AV_PIX_FMT_BGRA;
    if (drm == XB24) return AV_PIX_FMT_RGB0;
    if (drm == AB24) return AV_PIX_FMT_RGBA;
    return AV_PIX_FMT_NONE;
}

void pico_vkvideo_close(PicoVkVideo *s) {
    if (!s) return;
    av_packet_free(&s->packet);
    av_frame_free(&s->cached);
    av_frame_free(&s->vk_frame);
    av_frame_free(&s->vk_in_frame);
    av_frame_free(&s->drm_frame);
    avfilter_graph_free(&s->graph);
    avcodec_free_context(&s->codec);
    av_buffer_unref(&s->vk_in_frames);
    av_buffer_unref(&s->drm_frames);
    av_buffer_unref(&s->drm_dev);
    av_buffer_unref(&s->vk_dev);
    free(s);
}

PicoVkVideo *pico_vkvideo_open(const char *drm_node, unsigned w, unsigned h, unsigned pad,
                               unsigned rotation, int codec_id, int fps, int kbps,
                               int p010, char *error) {
    PicoVkVideo *s = calloc(1, sizeof(*s));
    REQUIRE(s);
    REQUIRE(codec_id >= 1 && codec_id <= 3);
    REQUIRE(!p010 || codec_id == 2);
    s->dst_w = w;
    s->dst_h = h;
    s->pad = pad;
    s->rotation = rotation;
    s->codec_id = codec_id;
    s->fps = fps;
    s->p010 = p010;
    s->last_packet_pts = AV_NOPTS_VALUE;
    s->packet = av_packet_alloc();
    s->drm_frame = av_frame_alloc();
    s->vk_in_frame = av_frame_alloc();
    s->vk_frame = av_frame_alloc();
    REQUIRE(s->packet && s->drm_frame && s->vk_in_frame && s->vk_frame);

    const char *dev = (drm_node && drm_node[0]) ? drm_node : NULL;
    // Derive Vulkan device from the requested DRM render node so we land on the exact GPU.
    if (dev) {
        int rc = av_hwdevice_ctx_create(&s->drm_dev, AV_HWDEVICE_TYPE_DRM, dev, NULL, 0);
        if (rc >= 0) {
            rc = av_hwdevice_ctx_create_derived(&s->vk_dev, AV_HWDEVICE_TYPE_VULKAN, s->drm_dev, 0);
        }
        if (rc < 0) {
            // Fallback: try direct Vulkan creation by device name/index if DRM derivation is unavailable.
            av_buffer_unref(&s->drm_dev);
            CHECK_AV(av_hwdevice_ctx_create(&s->vk_dev, AV_HWDEVICE_TYPE_VULKAN, dev, NULL, 0));
        }
    } else {
        CHECK_AV(av_hwdevice_ctx_create(&s->vk_dev, AV_HWDEVICE_TYPE_VULKAN, NULL, NULL, 0));
    }

    (void)kbps;
    return s;
fail:
    pico_vkvideo_close(s);
    return NULL;
}

static int open_codec(PicoVkVideo *s, AVBufferRef *hw_frames, int w, int h, int kbps, char *error) {
    REQUIRE(hw_frames);
    const char *enc_name = s->codec_id == 3 ? "av1_vulkan" : (s->codec_id == 2 ? "hevc_vulkan" : "h264_vulkan");
    const AVCodec *enc = avcodec_find_encoder_by_name(enc_name);
    REQUIRE(enc);
    AVCodecContext *c = s->codec = avcodec_alloc_context3(enc);
    REQUIRE(c);
    c->hw_frames_ctx = av_buffer_ref(hw_frames);
    c->width = w;
    c->height = h;
    c->pix_fmt = AV_PIX_FMT_VULKAN;
    c->time_base = (AVRational){1, s->fps};
    c->framerate = (AVRational){s->fps, 1};
    c->bit_rate = c->rc_max_rate = (int64_t)kbps * 1000;
    c->rc_buffer_size = FFMAX(1000000LL, c->bit_rate * 2 / s->fps);
    c->gop_size = s->fps * 2;
    c->max_b_frames = 0;
    c->refs = 1;
    if (av_opt_find(c->priv_data, "tune", NULL, 0, 0))
        av_opt_set(c->priv_data, "tune", "ull", 0);
    if (av_opt_find(c->priv_data, "rc_mode", NULL, 0, 0))
        av_opt_set(c->priv_data, "rc_mode", "cbr", 0);
    if (s->p010 && av_opt_find(c->priv_data, "profile", NULL, 0, 0))
        av_opt_set(c->priv_data, "profile", "main10", 0);
    CHECK_AV(avcodec_open2(c, enc, NULL));
    return 0;
fail:
    avcodec_free_context(&s->codec);
    return -1;
}

static AVFilterContext *add_vk_filter(AVFilterGraph *graph, const char *name,
                                      const char *inst, const char *opts,
                                      AVBufferRef *vk_dev, AVFilterContext *prev,
                                      char *error) {
    const AVFilter *flt = avfilter_get_by_name(name);
    if (!flt) {
        snprintf(error, 256, "missing FFmpeg filter: %s", name);
        return NULL;
    }
    AVFilterContext *f = avfilter_graph_alloc_filter(graph, flt, inst);
    if (!f) {
        snprintf(error, 256, "avfilter_graph_alloc_filter(%s) failed", name);
        return NULL;
    }
    // CRITICAL: set hw_device_ctx BEFORE avfilter_init_str so libplacebo/Vulkan
    // filters advertise AV_PIX_FMT_VULKAN on their pads during graph negotiation.
    f->hw_device_ctx = av_buffer_ref(vk_dev);
    int rc = avfilter_init_str(f, opts);
    if (rc < 0) {
        snprintf(error, 256, "avfilter_init_str(%s, %s): %s", name, opts ? opts : "", av_err2str(rc));
        return NULL;
    }
    rc = avfilter_link(prev, 0, f, 0);
    if (rc < 0) {
        snprintf(error, 256, "avfilter_link(%s): %s", name, av_err2str(rc));
        return NULL;
    }
    return f;
}

static int init_graph_and_codec(PicoVkVideo *s, int src_w, int src_h, uint32_t drm_fourcc,
                                int kbps, char *error) {
    avfilter_graph_free(&s->graph);
    avcodec_free_context(&s->codec);
    av_buffer_unref(&s->vk_in_frames);
    av_buffer_unref(&s->drm_frames);

    enum AVPixelFormat sw_fmt = drm_to_sw_pixfmt(drm_fourcc);
    REQUIRE(sw_fmt != AV_PIX_FMT_NONE);

    s->graph = avfilter_graph_alloc();
    REQUIRE(s->graph);

    const AVFilter *bufsrc = avfilter_get_by_name("buffer");
    const AVFilter *bufsink = avfilter_get_by_name("buffersink");
    REQUIRE(bufsrc && bufsink);

    s->src_ctx = avfilter_graph_alloc_filter(s->graph, bufsrc, "in");
    REQUIRE(s->src_ctx);
    CHECK_AV(avfilter_graph_create_filter(&s->sink_ctx, bufsink, "out", NULL, NULL, s->graph));

    // Attach a DRM hwframes context describing the incoming DMA-BUF format before init.
    AVBufferSrcParameters *par = av_buffersrc_parameters_alloc();
    REQUIRE(par);
    par->format = AV_PIX_FMT_DRM_PRIME;
    par->width = src_w;
    par->height = src_h;
    par->time_base = (AVRational){1, s->fps};
    par->sample_aspect_ratio = (AVRational){1, 1};
    AVBufferRef *drm_ref = s->drm_dev;
    AVBufferRef *tmp_drm = NULL;
    if (!drm_ref) {
        CHECK_AV(av_hwdevice_ctx_create_derived(&tmp_drm, AV_HWDEVICE_TYPE_DRM, s->vk_dev, 0));
        drm_ref = tmp_drm;
    }
    AVBufferRef *drm_frames = av_hwframe_ctx_alloc(drm_ref);
    av_buffer_unref(&tmp_drm);
    if (!drm_frames) {
        av_free(par);
        snprintf(error, 256, "av_hwframe_ctx_alloc(DRM) failed");
        goto fail;
    }
    AVHWFramesContext *fctx = (AVHWFramesContext *)drm_frames->data;
    fctx->format = AV_PIX_FMT_DRM_PRIME;
    fctx->sw_format = sw_fmt;
    fctx->width = src_w;
    fctx->height = src_h;
    int rc = av_hwframe_ctx_init(drm_frames);
    if (rc < 0) {
        av_buffer_unref(&drm_frames);
        av_free(par);
        snprintf(error, 256, "av_hwframe_ctx_init(DRM): %s", av_err2str(rc));
        goto fail;
    }
    s->drm_frames = drm_frames;
    CHECK_AV(av_hwframe_ctx_create_derived(&s->vk_in_frames, AV_PIX_FMT_VULKAN, s->vk_dev, s->drm_frames, 0));
    par->format = AV_PIX_FMT_VULKAN;
    par->hw_frames_ctx = av_buffer_ref(s->vk_in_frames);
    rc = av_buffersrc_parameters_set(s->src_ctx, par);
    av_free(par);
    if (rc < 0) {
        snprintf(error, 256, "av_buffersrc_parameters_set: %s", av_err2str(rc));
        goto fail;
    }
    CHECK_AV(avfilter_init_str(s->src_ctx, NULL));

    char opts[256];
    const char *out_fmt = s->p010 ? "p010" : "nv12";
    unsigned coded_w = s->dst_w + s->pad;
    AVFilterContext *cur = s->src_ctx;
    if (avfilter_get_by_name("libplacebo")) {
        snprintf(opts, sizeof(opts),
                 "w=%u:h=%u:format=%s:colorspace=bt709:range=limited:upscaler=none:downscaler=bilinear",
                 coded_w, s->dst_h, out_fmt);
        cur = add_vk_filter(s->graph, "libplacebo", "placebo", opts, s->vk_dev, cur, error);
    } else {
        snprintf(opts, sizeof(opts), "w=%u:h=%u:format=%s", coded_w, s->dst_h, out_fmt);
        cur = add_vk_filter(s->graph, "scale_vulkan", "scalevk", opts, s->vk_dev, cur, error);
    }
    if (!cur) goto fail;
    if (s->rotation == 1) {
        cur = add_vk_filter(s->graph, "transpose_vulkan", "rot", "dir=clock", s->vk_dev, cur, error);
        if (!cur) goto fail;
    } else if (s->rotation == 2) {
        cur = add_vk_filter(s->graph, "vflip_vulkan", "vflip", NULL, s->vk_dev, cur, error);
        if (!cur) goto fail;
        cur = add_vk_filter(s->graph, "hflip_vulkan", "hflip", NULL, s->vk_dev, cur, error);
        if (!cur) goto fail;
    } else if (s->rotation == 3) {
        cur = add_vk_filter(s->graph, "transpose_vulkan", "rot", "dir=cclock", s->vk_dev, cur, error);
        if (!cur) goto fail;
    }
    CHECK_AV(avfilter_link(cur, 0, s->sink_ctx, 0));
    CHECK_AV(avfilter_graph_config(s->graph, NULL));

    AVBufferRef *sink_hw = av_buffersink_get_hw_frames_ctx(s->sink_ctx);
    if (sink_hw) {
        if (open_codec(s, sink_hw, av_buffersink_get_w(s->sink_ctx),
                       av_buffersink_get_h(s->sink_ctx), kbps, error) < 0) goto fail;
    }

    s->graph_w = src_w;
    s->graph_h = src_h;
    s->graph_drm = drm_fourcc;
    return 0;
fail:
    return -1;
}

static void free_drm_desc(void *opaque, uint8_t *data) {
    (void)opaque;
    AVDRMFrameDescriptor *d = (AVDRMFrameDescriptor *)data;
    if (!d) return;
    for (int i = 0; i < d->nb_objects; i++) {
        if (d->objects[i].fd >= 0) close(d->objects[i].fd);
    }
    av_free(d);
}

int pico_vkvideo_encode_dmabuf(PicoVkVideo *s, unsigned num_planes,
                               const int fds[4], const unsigned strides[4],
                               const unsigned offsets[4], unsigned src_w, unsigned src_h,
                               uint32_t drm_fourcc, uint64_t modifier, int kbps, int idr,
                               const uint8_t **data, int64_t *pts, char *error) {
    REQUIRE(s && num_planes >= 1 && num_planes <= 4 && fds && strides && offsets);
    if (!s->graph || s->graph_w != (int)src_w || s->graph_h != (int)src_h || s->graph_drm != drm_fourcc) {
        if (init_graph_and_codec(s, (int)src_w, (int)src_h, drm_fourcc, kbps, error) < 0) goto fail;
    }

    AVDRMFrameDescriptor *desc = av_mallocz(sizeof(*desc));
    REQUIRE(desc);
    for (int i = 0; i < AV_DRM_MAX_PLANES; i++) desc->objects[i].fd = -1;
    desc->nb_layers = 1;
    desc->layers[0].format = drm_fourcc;
    desc->layers[0].nb_planes = (int)num_planes;

    struct stat obj_stats[4] = {0};
    int obj_count = 0;
    for (unsigned p = 0; p < num_planes; p++) {
        struct stat st = {0};
        if (fds[p] < 0 || fstat(fds[p], &st) != 0) {
            free_drm_desc(NULL, (uint8_t *)desc);
            snprintf(error, 256, "DMA-BUF fstat failed on plane %u", p);
            goto fail;
        }
        int idx = -1;
        for (int j = 0; j < obj_count; j++) {
            if (obj_stats[j].st_dev == st.st_dev && obj_stats[j].st_ino == st.st_ino) {
                idx = j;
                break;
            }
        }
        if (idx < 0) {
            int dup_fd = dup(fds[p]);
            if (dup_fd < 0) {
                free_drm_desc(NULL, (uint8_t *)desc);
                snprintf(error, 256, "dup DMA-BUF fd failed");
                goto fail;
            }
            off_t end = lseek(dup_fd, 0, SEEK_END);
            size_t min_sz = (size_t)offsets[p] + (size_t)strides[p] * src_h;
            idx = obj_count++;
            obj_stats[idx] = st;
            desc->objects[idx].fd = dup_fd;
            desc->objects[idx].size = (end > 0 && (size_t)end >= min_sz) ? (size_t)end : min_sz;
            desc->objects[idx].format_modifier = modifier;
        }
        desc->layers[0].planes[p].object_index = idx;
        desc->layers[0].planes[p].offset = (ptrdiff_t)offsets[p];
        desc->layers[0].planes[p].pitch = (ptrdiff_t)strides[p];
    }
    desc->nb_objects = obj_count;

    av_frame_unref(s->drm_frame);
    s->drm_frame->format = AV_PIX_FMT_DRM_PRIME;
    s->drm_frame->width = (int)src_w;
    s->drm_frame->height = (int)src_h;
    s->drm_frame->pts = s->pts++;
    s->drm_frame->data[0] = (uint8_t *)desc;
    if (s->drm_frames) {
        s->drm_frame->hw_frames_ctx = av_buffer_ref(s->drm_frames);
    }
    s->drm_frame->buf[0] = av_buffer_create((uint8_t *)desc, sizeof(*desc), free_drm_desc, NULL, 0);
    if (!s->drm_frame->buf[0]) {
        free_drm_desc(NULL, (uint8_t *)desc);
        snprintf(error, 256, "av_buffer_create failed");
        goto fail;
    }

    av_frame_unref(s->vk_in_frame);
    s->vk_in_frame->format = AV_PIX_FMT_VULKAN;
    s->vk_in_frame->hw_frames_ctx = av_buffer_ref(s->vk_in_frames);
    CHECK_AV(av_hwframe_map(s->vk_in_frame, s->drm_frame, AV_HWFRAME_MAP_READ));
    s->vk_in_frame->pts = s->drm_frame->pts;
    av_frame_unref(s->drm_frame);

    CHECK_AV(av_buffersrc_add_frame_flags(s->src_ctx, s->vk_in_frame, AV_BUFFERSRC_FLAG_KEEP_REF));
    av_frame_unref(s->vk_in_frame);
    av_frame_unref(s->vk_frame);
    int sink_rc = av_buffersink_get_frame(s->sink_ctx, s->vk_frame);
    if (sink_rc == AVERROR(EAGAIN)) return 0;
    CHECK_AV(sink_rc);
    if (!s->codec) {
        if (!s->vk_frame->hw_frames_ctx) {
            snprintf(error, 256, "Vulkan filter output missing hw_frames_ctx (pix_fmt=%d)", s->vk_frame->format);
            goto fail;
        }
        if (open_codec(s, s->vk_frame->hw_frames_ctx, s->vk_frame->width, s->vk_frame->height, kbps, error) < 0) {
            goto fail;
        }
    }
    s->vk_frame->pict_type = idr ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
    CHECK_AV(avcodec_send_frame(s->codec, s->vk_frame));
    av_frame_unref(s->cached);
    s->cached = av_frame_clone(s->vk_frame);
    av_frame_unref(s->vk_frame);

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
    av_frame_unref(s->drm_frame);
    av_frame_unref(s->vk_in_frame);
    av_frame_unref(s->vk_frame);
    return -1;
}

int pico_vkvideo_repeat_cached(PicoVkVideo *s, int idr,
                               const uint8_t **data, int64_t *pts, char *error) {
    REQUIRE(s && s->codec && s->cached);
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
    return -1;
}
