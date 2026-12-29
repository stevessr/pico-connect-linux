// Included by native_vpl.c.
int pico_vpl_sync_slot(PicoVpl *s, int slot, char *error) {
    REQUIRE(s && slot >= 0 && slot < PICO_VPL_SLOTS);
    if (s->slot_fence_dst[slot] != VA_INVALID_ID) {
        VAStatus rc = vaSyncSurface(s->display, s->slot_fence_dst[slot]);
        s->slot_fence_dst[slot] = VA_INVALID_ID;
        release_surface(&s->slot_fence_surf[slot]);
        if (rc != VA_STATUS_SUCCESS) {
            snprintf(error, 256, "vaSyncSurface: %s", vaErrorStr(rc));
            return -1;
        }
    }
    return 0;
fail:
    return -1;
}

static int create_pipeline(PicoVpl *s, int slot, char *error) {
    s->region = (VARectangle){0, 0, (uint16_t)s->width, (uint16_t)s->height};
    VAProcPipelineParameterBuffer p = {0};
    p.surface = s->inputs[slot];
    if (s->has_src_region[slot]) {
        p.surface_region = &s->src_region[slot];
    }
    p.output_region = &s->region;
    p.output_background_color = 0xff000000;
    p.rotation_state = s->rotation;
    p.output_color_standard = s->bt601 ? VAProcColorStandardBT601 : VAProcColorStandardBT709;
    p.input_color_properties.color_range = VA_SOURCE_RANGE_FULL;
    p.output_color_properties.color_range = s->full ? VA_SOURCE_RANGE_FULL : VA_SOURCE_RANGE_REDUCED;
    p.filter_flags = VA_FILTER_SCALING_FAST;
    CHECK_VA(vaCreateBuffer(s->display, s->context, VAProcPipelineParameterBufferType,
                            sizeof(p), 1, &p, &s->pipelines[slot]));
    return 0;
fail:
    return -1;
}

int pico_vpl_bind_slot_planes(PicoVpl *s, int slot, unsigned num_planes,
                              const int fds[4], const unsigned strides[4],
                              const unsigned offsets[4], unsigned w, unsigned h,
                              unsigned drm, uint64_t modifier,
                              unsigned src_x, unsigned src_y, unsigned src_w, unsigned src_h,
                              char *error) {
    REQUIRE(s && slot >= 0 && slot < PICO_VPL_SLOTS);
    REQUIRE(num_planes >= 1 && num_planes <= 4 && fds && strides && offsets);
    unsigned va_fourcc = drm_to_va_fourcc(drm);
    REQUIRE(va_fourcc != 0);
    if (src_w != 0 || src_h != 0) {
        REQUIRE(src_w >= 4 && src_h >= 4 &&
                src_x <= INT16_MAX && src_y <= INT16_MAX &&
                src_w <= UINT16_MAX && src_h <= UINT16_MAX &&
                src_x + src_w <= w && src_y + src_h <= h);
    }
    if (pico_vpl_sync_slot(s, slot, error) < 0) goto fail;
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
    s->slot_is_nv12[slot] = 0;
    return create_pipeline(s, slot, error);
fail:
    return -1;
}

int pico_vpl_bind_slot_crop(PicoVpl *s, int slot, int fd, unsigned w, unsigned h,
                            unsigned stride, unsigned drm, uint64_t modifier,
                            unsigned src_x, unsigned src_y, unsigned src_w, unsigned src_h,
                            char *error) {
    int fds[4] = {fd, -1, -1, -1};
    unsigned strides[4] = {stride, 0, 0, 0};
    unsigned offsets[4] = {0, 0, 0, 0};
    return pico_vpl_bind_slot_planes(s, slot, 1, fds, strides, offsets,
                                     w, h, drm, modifier,
                                     src_x, src_y, src_w, src_h, error);
}

// Import a linear NV12 DMA-BUF slice (e.g. one eye from a stacked stereo VkBuffer) into VA VPP.
int pico_vpl_bind_slot_nv12(PicoVpl *s, int slot, int fd, unsigned eye_w, unsigned eye_h,
                            unsigned pitch, unsigned eye_offset, unsigned total_size,
                            char *error) {
    REQUIRE(s && slot >= 0 && slot < PICO_VPL_SLOTS);
    REQUIRE(fd >= 0 && eye_w >= 4 && eye_h >= 4 && pitch >= eye_w);
    if (pico_vpl_sync_slot(s, slot, error) < 0) goto fail;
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
    s->slot_is_nv12[slot] = 1;
    s->slot_w[slot] = eye_w;
    s->slot_h[slot] = eye_h;
    return create_pipeline(s, slot, error);
fail:
    return -1;
}

int pico_vpl_bind_slot(PicoVpl *s, int slot, int fd, unsigned w, unsigned h,
                       unsigned stride, unsigned drm, uint64_t modifier, char *error) {
    return pico_vpl_bind_slot_crop(s, slot, fd, w, h, stride, drm, modifier,
                                   0, 0, 0, 0, error);
}

int pico_vpl_direct_nv12_used(const PicoVpl *s) {
    return s ? s->direct_nv12_used : 0;
}

int pico_vpl_slot_is_direct_nv12(const PicoVpl *s, int slot) {
    return (s && slot >= 0 && slot < PICO_VPL_SLOTS && s->slot_is_nv12[slot] && s->direct_nv12_used) ? 1 : 0;
}

int pico_vpl_intra_refresh_active(const PicoVpl *s) {
    return s ? s->intra_refresh_active : 0;
}

static mfxFrameSurface1 *try_direct_nv12(PicoVpl *s, int slot) {
    if (s->direct_nv12_disabled || !s->mem_iface || !s->mem_iface->ImportFrameSurface) {
        return NULL;
    }
    if (!s->slot_is_nv12[slot] || s->inputs[slot] == VA_INVALID_ID ||
        s->p010 || s->pad != 0 || s->rotation != 0 ||
        s->slot_w[slot] != s->width || s->slot_h[slot] != s->height) {
        return NULL;
    }
    mfxSurfaceVAAPI va_surf = {0};
    va_surf.SurfaceInterface.Header.SurfaceType = MFX_SURFACE_TYPE_VAAPI;
    va_surf.SurfaceInterface.Header.SurfaceFlags = MFX_SURFACE_FLAG_IMPORT_SHARED;
    va_surf.SurfaceInterface.Header.StructSize = sizeof(va_surf);
    va_surf.vaDisplay = s->display;
    va_surf.vaSurfaceID = s->inputs[slot];
    mfxFrameSurface1 *imported = NULL;
    mfxStatus st = s->mem_iface->ImportFrameSurface(
        s->mem_iface,
        MFX_SURFACE_COMPONENT_ENCODE,
        &va_surf.SurfaceInterface.Header,
        &imported);
    if (st == MFX_ERR_NONE && imported) {
        s->direct_nv12_used = 1;
        if (imported->FrameInterface && imported->FrameInterface->AddRef) {
            imported->FrameInterface->AddRef(imported);
        }
        release_surface(&s->slot_fence_surf[slot]);
        s->slot_fence_surf[slot] = imported;
        s->slot_fence_dst[slot] = s->inputs[slot];
        return imported;
    }
    s->direct_nv12_disabled = 1;
    return NULL;
}

void *pico_vpl_vpp(PicoVpl *s, int slot, char *error) {
    mfxFrameSurface1 *surf = NULL;
    REQUIRE(s && slot >= 0 && slot < PICO_VPL_SLOTS);
    if (s->slot_fence_dst[slot] != VA_INVALID_ID) {
        if (pico_vpl_sync_slot(s, slot, error) < 0) goto fail;
    }
    mfxFrameSurface1 *direct = try_direct_nv12(s, slot);
    if (direct) return direct;
    REQUIRE(s->pipelines[slot] != VA_INVALID_ID);
    mfxStatus st = s->fn_getsurf(s->session, &surf);
    if (st != MFX_ERR_NONE || !surf) {
        snprintf(error, 256, "MFXMemory_GetSurfaceForEncode failed: %d", st);
        goto fail;
    }
    mfxHDL hdl = NULL;
    mfxResourceType rtype = 0;
    st = surf->FrameInterface->GetNativeHandle(surf, &hdl, &rtype);
    if (st != MFX_ERR_NONE || !hdl) {
        snprintf(error, 256, "GetNativeHandle failed: %d", st);
        goto fail;
    }
    VASurfaceID dst = *(VASurfaceID *)hdl;
    CHECK_VA(vaBeginPicture(s->display, s->context, dst));
    CHECK_VA(vaRenderPicture(s->display, s->context, &s->pipelines[slot], 1));
    CHECK_VA(vaEndPicture(s->display, s->context));
    if (surf->FrameInterface->AddRef) {
        surf->FrameInterface->AddRef(surf);
    }
    release_surface(&s->slot_fence_surf[slot]);
    s->slot_fence_surf[slot] = surf;
    s->slot_fence_dst[slot] = dst;
    return surf;
fail:
    release_surface(&surf);
    return NULL;
}
