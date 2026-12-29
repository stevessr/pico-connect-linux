// Included by native_vulkan_video.c.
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
                               const uint8_t **data, int64_t *pts, char *error,
                               const uint32_t damage_groups[4]) {
    REQUIRE(s && num_planes >= 1 && num_planes <= 4 && fds && strides && offsets);
#ifdef PICO_HAS_VKVIDEO_DIRECT_SPV
    if (s->use_direct && s->dc.ready) {
        return encode_direct_dmabuf(s, num_planes, fds, strides, offsets,
                                    src_w, src_h, drm_fourcc, modifier, idr, data, pts, error,
                                    damage_groups);
    }
#else
    (void)damage_groups;
#endif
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
    CHECK_AV(av_frame_ref(s->cached, s->vk_frame));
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

size_t pico_vkvideo_get_modifiers(const PicoVkVideo *s, uint32_t drm_fourcc,
                                   uint64_t *out, size_t max_out) {
    if (!s || !s->vk_dev || !out || max_out == 0) return 0;
    AVHWDeviceContext *hwdev = (AVHWDeviceContext *)s->vk_dev->data;
    if (!hwdev || !hwdev->hwctx) return 0;
    AVVulkanDeviceContext *vkctx = (AVVulkanDeviceContext *)hwdev->hwctx;
    if (!vkctx->phys_dev || !vkctx->get_proc_addr) return 0;
    PFN_vkGetPhysicalDeviceFormatProperties2 get_fp2 =
        (PFN_vkGetPhysicalDeviceFormatProperties2)vkctx->get_proc_addr(
            vkctx->inst, "vkGetPhysicalDeviceFormatProperties2");
    if (!get_fp2) return 0;
    uint32_t swap = 0;
    VkFormat fmt = drm_to_vk_format(drm_fourcc, &swap);
    if (fmt == VK_FORMAT_UNDEFINED) return 0;
    VkDrmFormatModifierPropertiesListEXT list = {
        .sType = VK_STRUCTURE_TYPE_DRM_FORMAT_MODIFIER_PROPERTIES_LIST_EXT,
    };
    VkFormatProperties2 fp2 = {
        .sType = VK_STRUCTURE_TYPE_FORMAT_PROPERTIES_2,
        .pNext = &list,
    };
    get_fp2(vkctx->phys_dev, fmt, &fp2);
    if (list.drmFormatModifierCount == 0) return 0;
    uint32_t count = list.drmFormatModifierCount;
    VkDrmFormatModifierPropertiesEXT *props = calloc(count, sizeof(*props));
    if (!props) return 0;
    list.pDrmFormatModifierProperties = props;
    get_fp2(vkctx->phys_dev, fmt, &fp2);
    size_t n = 0;
    int has_linear = 0;
    for (uint32_t i = 0; i < list.drmFormatModifierCount && n < max_out; i++) {
        if ((props[i].drmFormatModifierTilingFeatures & VK_FORMAT_FEATURE_SAMPLED_IMAGE_BIT) == 0) continue;
        if (props[i].drmFormatModifierPlaneCount < 1 || props[i].drmFormatModifierPlaneCount > 4) continue;
        uint64_t mod = props[i].drmFormatModifier;
        if (mod == 0) {
            has_linear = 1;
            continue;
        }
        int dup = 0;
        for (size_t j = 0; j < n; j++) {
            if (out[j] == mod) { dup = 1; break; }
        }
        if (!dup) out[n++] = mod;
    }
    if (has_linear && n < max_out) out[n++] = 0;
    free(props);
    return n;
}

int pico_vkvideo_repeat_cached(PicoVkVideo *s, int idr,
                               const uint8_t **data, int64_t *pts, char *error) {
    REQUIRE(s && s->codec && s->cached && s->cached->buf[0]);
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
