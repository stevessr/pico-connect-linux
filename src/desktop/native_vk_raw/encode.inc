// Included by native_vk_raw.c.
static RawDmabufEntry *raw_import_dmabuf(PicoVkRaw *s, unsigned num_planes,
                                         const int fds[4], const unsigned strides[4],
                                         const unsigned offsets[4], unsigned src_w, unsigned src_h,
                                         uint32_t drm_fourcc, uint64_t modifier, char *error) {
    VkFormat fmt = drm_to_vk_rgb(drm_fourcc);
    if (fmt == VK_FORMAT_UNDEFINED || num_planes == 0 || num_planes > 4) {
        snprintf(error, 256, "unsupported DMA-BUF format");
        return NULL;
    }
    struct stat st0 = {0};
    if (fds[0] < 0 || fstat(fds[0], &st0) != 0) {
        snprintf(error, 256, "DMA-BUF fstat failed");
        return NULL;
    }
    for (int i = 0; i < VKRAW_DMABUF_CACHE; i++) {
        RawDmabufEntry *e = &s->dmabuf_cache[i];
        if (e->image && e->dev == (uint64_t)st0.st_dev && e->ino == (uint64_t)st0.st_ino &&
            e->w == src_w && e->h == src_h && e->fourcc == drm_fourcc &&
            e->modifier == modifier && e->num_planes == num_planes) {
            return e;
        }
    }
    RawDmabufEntry *e = &s->dmabuf_cache[s->dmabuf_lru++ % VKRAW_DMABUF_CACHE];
    if (e->view || e->image || e->mem) {
        // Ensure no in-flight compute/encode slot still references this imported image
        // without clearing enc_in_flight (which harvest_slot still needs to read back).
        for (int i = 0; i < VKRAW_SLOTS; i++) {
            RawFrameSlot *sl = &s->slots[i];
            if (sl->enc_in_flight &&
                s->wait_fences(s->dev, 1, &sl->enc_fence, VK_TRUE, UINT64_MAX) != VK_SUCCESS) {
                snprintf(error, 256, "vkWaitForFences(dmabuf evict enc) failed");
                return NULL;
            }
            if (sl->comp_submitted &&
                s->wait_fences(s->dev, 1, &sl->comp_fence, VK_TRUE, UINT64_MAX) != VK_SUCCESS) {
                snprintf(error, 256, "vkWaitForFences(dmabuf evict comp) failed");
                return NULL;
            }
        }
    }
    if (e->view) {
        uint32_t evict_idx = (uint32_t)(e - s->dmabuf_cache);
        for (int i = 0; i < VKRAW_SLOTS; i++) {
            if (s->slots[i].bound_src_view[evict_idx] == e->view) {
                s->slots[i].bound_src_view[evict_idx] = VK_NULL_HANDLE;
            }
        }
        s->destroy_view(s->dev, e->view, NULL);
    }
    if (e->image) s->destroy_image(s->dev, e->image, NULL);
    if (e->mem) s->free_mem(s->dev, e->mem, NULL);
    memset(e, 0, sizeof(*e));

    VkSubresourceLayout layouts[4] = {0};
    for (unsigned p = 0; p < num_planes; p++) {
        layouts[p].offset = offsets[p];
        layouts[p].rowPitch = strides[p];
    }
    int dup_fd = fcntl(fds[0], F_DUPFD_CLOEXEC, 0);
    if (dup_fd < 0) { snprintf(error, 256, "fcntl dup failed"); return NULL; }
    VkImageDrmFormatModifierExplicitCreateInfoEXT mci = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_EXPLICIT_CREATE_INFO_EXT,
        .drmFormatModifier = modifier,
        .drmFormatModifierPlaneCount = num_planes,
        .pPlaneLayouts = layouts,
    };
    VkExternalMemoryImageCreateInfo eci = {
        .sType = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO,
        .pNext = &mci,
        .handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
    };
    VkImageCreateInfo ici = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
        .pNext = &eci,
        .imageType = VK_IMAGE_TYPE_2D,
        .format = fmt,
        .extent = {src_w, src_h, 1},
        .mipLevels = 1, .arrayLayers = 1, .samples = VK_SAMPLE_COUNT_1_BIT,
        .tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT,
        .usage = VK_IMAGE_USAGE_SAMPLED_BIT,
        .sharingMode = VK_SHARING_MODE_EXCLUSIVE,
        .initialLayout = VK_IMAGE_LAYOUT_UNDEFINED,
    };
    if (s->create_image(s->dev, &ici, NULL, &e->image) != VK_SUCCESS) {
        close(dup_fd); snprintf(error, 256, "vkCreateImage(raw dmabuf) failed"); return NULL;
    }
    VkMemoryRequirements req = {0};
    s->get_img_req(s->dev, e->image, &req);
    VkMemoryFdPropertiesKHR fp = {.sType = VK_STRUCTURE_TYPE_MEMORY_FD_PROPERTIES_KHR};
    if (s->get_fd_props(s->dev, VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT, dup_fd, &fp) != VK_SUCCESS) {
        close(dup_fd); s->destroy_image(s->dev, e->image, NULL); e->image = VK_NULL_HANDLE;
        snprintf(error, 256, "vkGetMemoryFdPropertiesKHR failed"); return NULL;
    }
    uint32_t bits = req.memoryTypeBits & fp.memoryTypeBits;
    int mt = find_mem(&s->mem_props, bits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    if (mt < 0) mt = find_mem(&s->mem_props, bits, 0);
    VkImportMemoryFdInfoKHR imp = {.sType = VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR, .handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT, .fd = dup_fd};
    VkMemoryDedicatedAllocateInfo ded = {.sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO, .pNext = &imp, .image = e->image};
    VkMemoryAllocateInfo mai = {.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, .pNext = &ded, .allocationSize = req.size, .memoryTypeIndex = (uint32_t)mt};
    if (mt < 0 || s->alloc_mem(s->dev, &mai, NULL, &e->mem) != VK_SUCCESS) {
        close(dup_fd); s->destroy_image(s->dev, e->image, NULL); e->image = VK_NULL_HANDLE;
        snprintf(error, 256, "vkAllocateMemory(raw dmabuf) failed"); return NULL;
    }
    if (s->bind_img_mem(s->dev, e->image, e->mem, 0) != VK_SUCCESS) {
        s->free_mem(s->dev, e->mem, NULL); s->destroy_image(s->dev, e->image, NULL);
        e->image = VK_NULL_HANDLE; e->mem = VK_NULL_HANDLE;
        snprintf(error, 256, "vkBindImageMemory(raw dmabuf) failed"); return NULL;
    }
    VkImageViewCreateInfo iv = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO, .image = e->image, .viewType = VK_IMAGE_VIEW_TYPE_2D,
        .format = fmt, .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
    };
    if (s->create_view(s->dev, &iv, NULL, &e->view) != VK_SUCCESS) {
        s->free_mem(s->dev, e->mem, NULL); s->destroy_image(s->dev, e->image, NULL);
        e->image = VK_NULL_HANDLE; e->mem = VK_NULL_HANDLE;
        snprintf(error, 256, "vkCreateImageView(raw dmabuf) failed"); return NULL;
    }
    e->dev = (uint64_t)st0.st_dev;
    e->ino = (uint64_t)st0.st_ino;
    e->w = src_w; e->h = src_h; e->fourcc = drm_fourcc; e->modifier = modifier; e->num_planes = num_planes;
    e->layout = VK_IMAGE_LAYOUT_UNDEFINED;
    return e;
}

static int harvest_slot(PicoVkRaw *s, uint32_t slot, const uint8_t **data, int64_t *pts, char *error) {
    RawFrameSlot *sl = &s->slots[slot];
    if (!sl->enc_in_flight) return 0;
    if (s->wait_fences(s->dev, 1, &sl->enc_fence, VK_TRUE, UINT64_MAX) != VK_SUCCESS) {
        sl->enc_in_flight = 0;
        snprintf(error, 256, "vkWaitForFences(enc) failed");
        return -1;
    }
    sl->enc_in_flight = 0;
    uint32_t results[3] = {0};
    VkResult qr = s->get_qp_results(s->dev, sl->query_pool, 0, 1, sizeof(results), results, sizeof(results),
                                    VK_QUERY_RESULT_WAIT_BIT | VK_QUERY_RESULT_WITH_STATUS_BIT_KHR);
    if (qr != VK_SUCCESS || results[2] == 0 || results[1] == 0) {
        snprintf(error, 256, "video encode feedback query failed qr=%d offset=%u bytes=%u status=%u",
                 (int)qr, results[0], results[1], results[2]);
        return -1;
    }
    uint32_t off = results[0], bytes = results[1];
    if ((uint64_t)off + bytes > s->bs_alloc_size) {
        snprintf(error, 256, "bitstream overflow off=%u bytes=%u", off, bytes);
        return -1;
    }
    *pts = sl->enc_pts;
    if (sl->enc_is_idr && s->hdr_len > 0) {
        size_t need = s->hdr_len + bytes;
        if (need > s->out_cap) {
            uint8_t *nbuf = realloc(s->out_buf, need);
            if (!nbuf) { snprintf(error, 256, "oom out_buf"); return -1; }
            s->out_buf = nbuf;
            s->out_cap = need;
        }
        memcpy(s->out_buf, s->hdr_buf, s->hdr_len);
        memcpy(s->out_buf + s->hdr_len, sl->bs_mapped + off, bytes);
        *data = s->out_buf;
        return (int)need;
    }
    *data = sl->bs_mapped + off;
    return (int)bytes;
}

static int submit_encode_slot(PicoVkRaw *s, uint32_t slot, int idr, int wait_comp, char *error) {
    RawFrameSlot *sl = &s->slots[slot];
    int is_idr = (idr || !s->dpb_valid) ? 1 : 0;
    uint32_t cur_slot = is_idr ? 0u : (s->frame_num & 1u);
    uint32_t ref_slot = cur_slot ^ 1u;
    uint32_t fn = is_idr ? 0u : (s->frame_num & 15u);
    uint32_t ref_fn = (s->frame_num > 0) ? ((s->frame_num - 1u) & 15u) : 0u;
    int32_t poc = is_idr ? 0 : (int32_t)(s->gop_count & 255u);
    int32_t ref_poc = (s->gop_count > 0) ? (int32_t)((s->gop_count - 1u) & 255u) : 0;

    s->reset_fences(s->dev, 1, &sl->enc_fence);
    s->reset_cb(sl->enc_cb, 0);
    VkCommandBufferBeginInfo bi = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO, .flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT};
    if (s->begin_cb(sl->enc_cb, &bi) != VK_SUCCESS) {
        snprintf(error, 256, "vkBeginCommandBuffer(enc) failed");
        return -1;
    }

    if (s->cmd_barrier2) {
        VkImageMemoryBarrier2 b2[2];
        uint32_t nb2 = 0;
        if (sl->src_layout != VK_IMAGE_LAYOUT_VIDEO_ENCODE_SRC_KHR) {
            b2[nb2++] = (VkImageMemoryBarrier2){
                .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
                .srcStageMask = VK_PIPELINE_STAGE_2_NONE,
                .srcAccessMask = 0,
                .dstStageMask = VK_PIPELINE_STAGE_2_VIDEO_ENCODE_BIT_KHR,
                .dstAccessMask = VK_ACCESS_2_VIDEO_ENCODE_READ_BIT_KHR,
                .oldLayout = sl->src_layout,
                .newLayout = VK_IMAGE_LAYOUT_VIDEO_ENCODE_SRC_KHR,
                .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                .image = sl->src_img,
                .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
            };
            sl->src_layout = VK_IMAGE_LAYOUT_VIDEO_ENCODE_SRC_KHR;
        }
        if (s->dpb_layout == VK_IMAGE_LAYOUT_UNDEFINED) {
            b2[nb2++] = (VkImageMemoryBarrier2){
                .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
                .srcStageMask = VK_PIPELINE_STAGE_2_NONE,
                .srcAccessMask = 0,
                .dstStageMask = VK_PIPELINE_STAGE_2_VIDEO_ENCODE_BIT_KHR,
                .dstAccessMask = VK_ACCESS_2_VIDEO_ENCODE_READ_BIT_KHR | VK_ACCESS_2_VIDEO_ENCODE_WRITE_BIT_KHR,
                .oldLayout = VK_IMAGE_LAYOUT_UNDEFINED,
                .newLayout = VK_IMAGE_LAYOUT_VIDEO_ENCODE_DPB_KHR,
                .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                .image = s->dpb_img,
                .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 2},
            };
            s->dpb_layout = VK_IMAGE_LAYOUT_VIDEO_ENCODE_DPB_KHR;
        }
        if (nb2 > 0) {
            VkDependencyInfo dep = {
                .sType = VK_STRUCTURE_TYPE_DEPENDENCY_INFO,
                .imageMemoryBarrierCount = nb2,
                .pImageMemoryBarriers = b2,
            };
            s->cmd_barrier2(sl->enc_cb, &dep);
        }
    } else {
        VkImageMemoryBarrier bars[2] = {0};
        uint32_t nb = 0;
        if (sl->src_layout != VK_IMAGE_LAYOUT_VIDEO_ENCODE_SRC_KHR) {
            bars[nb++] = (VkImageMemoryBarrier){
                .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                .srcAccessMask = VK_ACCESS_MEMORY_WRITE_BIT,
                .dstAccessMask = VK_ACCESS_MEMORY_READ_BIT,
                .oldLayout = sl->src_layout,
                .newLayout = VK_IMAGE_LAYOUT_VIDEO_ENCODE_SRC_KHR,
                .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                .image = sl->src_img,
                .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
            };
            sl->src_layout = VK_IMAGE_LAYOUT_VIDEO_ENCODE_SRC_KHR;
        }
        if (s->dpb_layout == VK_IMAGE_LAYOUT_UNDEFINED) {
            bars[nb++] = (VkImageMemoryBarrier){
                .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                .oldLayout = VK_IMAGE_LAYOUT_UNDEFINED,
                .newLayout = VK_IMAGE_LAYOUT_VIDEO_ENCODE_DPB_KHR,
                .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                .image = s->dpb_img,
                .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 2},
            };
            s->dpb_layout = VK_IMAGE_LAYOUT_VIDEO_ENCODE_DPB_KHR;
        }
        if (nb > 0) {
            s->cmd_barrier(sl->enc_cb, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, 0, 0, NULL, 0, NULL, nb, bars);
        }
    }

    // dpb_views[i] are single-layer 2D views already selecting layer i, so baseArrayLayer is 0.
    VkVideoPictureResourceInfoKHR cur_pic = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_PICTURE_RESOURCE_INFO_KHR,
        .codedOffset = {0, 0},
        .codedExtent = {s->coded_w, s->coded_h},
        .baseArrayLayer = 0,
        .imageViewBinding = s->dpb_views[cur_slot],
    };
    VkVideoPictureResourceInfoKHR ref_pic = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_PICTURE_RESOURCE_INFO_KHR,
        .codedOffset = {0, 0},
        .codedExtent = {s->coded_w, s->coded_h},
        .baseArrayLayer = 0,
        .imageViewBinding = s->dpb_views[ref_slot],
    };
    VkVideoPictureResourceInfoKHR src_pic = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_PICTURE_RESOURCE_INFO_KHR,
        .codedOffset = {0, 0},
        .codedExtent = {s->coded_w, s->coded_h},
        .baseArrayLayer = 0,
        .imageViewBinding = sl->src_view_full,
    };

    // Initialize only the active codec's per-frame DPB reference structs.
    union {
        struct {
            StdVideoEncodeH264ReferenceInfo setup_std;
            VkVideoEncodeH264DpbSlotInfoKHR setup_dpb;
            StdVideoEncodeH264ReferenceInfo ref_std;
            VkVideoEncodeH264DpbSlotInfoKHR ref_dpb;
        } h264;
        struct {
            StdVideoEncodeH265ReferenceInfo setup_std;
            VkVideoEncodeH265DpbSlotInfoKHR setup_dpb;
            StdVideoEncodeH265ReferenceInfo ref_std;
            VkVideoEncodeH265DpbSlotInfoKHR ref_dpb;
        } h265;
    } dpb_u;
    void *setup_dpb_ptr;
    void *ref_dpb_ptr;
    if (s->codec_id == 2) {
        dpb_u.h265.setup_std = (StdVideoEncodeH265ReferenceInfo){
            .pic_type = is_idr ? STD_VIDEO_H265_PICTURE_TYPE_IDR : STD_VIDEO_H265_PICTURE_TYPE_P,
            .PicOrderCntVal = poc,
        };
        dpb_u.h265.setup_dpb = (VkVideoEncodeH265DpbSlotInfoKHR){
            .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H265_DPB_SLOT_INFO_KHR,
            .pStdReferenceInfo = &dpb_u.h265.setup_std,
        };
        dpb_u.h265.ref_std = (StdVideoEncodeH265ReferenceInfo){
            .pic_type = s->last_was_idr ? STD_VIDEO_H265_PICTURE_TYPE_IDR : STD_VIDEO_H265_PICTURE_TYPE_P,
            .PicOrderCntVal = ref_poc,
        };
        dpb_u.h265.ref_dpb = (VkVideoEncodeH265DpbSlotInfoKHR){
            .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H265_DPB_SLOT_INFO_KHR,
            .pStdReferenceInfo = &dpb_u.h265.ref_std,
        };
        setup_dpb_ptr = &dpb_u.h265.setup_dpb;
        ref_dpb_ptr = &dpb_u.h265.ref_dpb;
    } else {
        dpb_u.h264.setup_std = (StdVideoEncodeH264ReferenceInfo){
            .primary_pic_type = is_idr ? STD_VIDEO_H264_PICTURE_TYPE_IDR : STD_VIDEO_H264_PICTURE_TYPE_P,
            .FrameNum = fn,
            .PicOrderCnt = (int32_t)(fn * 2u),
        };
        dpb_u.h264.setup_dpb = (VkVideoEncodeH264DpbSlotInfoKHR){
            .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_DPB_SLOT_INFO_KHR,
            .pStdReferenceInfo = &dpb_u.h264.setup_std,
        };
        dpb_u.h264.ref_std = (StdVideoEncodeH264ReferenceInfo){
            .primary_pic_type = s->last_was_idr ? STD_VIDEO_H264_PICTURE_TYPE_IDR : STD_VIDEO_H264_PICTURE_TYPE_P,
            .FrameNum = ref_fn,
            .PicOrderCnt = (int32_t)(ref_fn * 2u),
        };
        dpb_u.h264.ref_dpb = (VkVideoEncodeH264DpbSlotInfoKHR){
            .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_DPB_SLOT_INFO_KHR,
            .pStdReferenceInfo = &dpb_u.h264.ref_std,
        };
        setup_dpb_ptr = &dpb_u.h264.setup_dpb;
        ref_dpb_ptr = &dpb_u.h264.ref_dpb;
    }

    VkVideoReferenceSlotInfoKHR setup_slot = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_REFERENCE_SLOT_INFO_KHR,
        .pNext = setup_dpb_ptr,
        .slotIndex = (int32_t)cur_slot,
        .pPictureResource = &cur_pic,
    };
    VkVideoReferenceSlotInfoKHR ref_slot_info = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_REFERENCE_SLOT_INFO_KHR,
        .pNext = ref_dpb_ptr,
        .slotIndex = (int32_t)ref_slot,
        .pPictureResource = &ref_pic,
    };

    VkVideoReferenceSlotInfoKHR begin_slots[2];
    uint32_t nbegin = 0;
    VkVideoReferenceSlotInfoKHR setup_begin = setup_slot;
    setup_begin.slotIndex = -1;
    begin_slots[nbegin++] = setup_begin;
    if (!is_idr) begin_slots[nbegin++] = ref_slot_info;

    // vkCmdResetQueryPool MUST be recorded outside a video coding scope.
    s->cmd_reset_qp(sl->enc_cb, sl->query_pool, 0, 1);

    VkVideoBeginCodingInfoKHR vbegin = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_BEGIN_CODING_INFO_KHR,
        .videoSession = s->session,
        .videoSessionParameters = s->params,
        .referenceSlotCount = nbegin,
        .pReferenceSlots = begin_slots,
    };
    s->cmd_begin_vc(sl->enc_cb, &vbegin);

    if (s->rc_dirty) {
        VkVideoEncodeH264RateControlLayerInfoKHR h264_rcl = {
            .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_RATE_CONTROL_LAYER_INFO_KHR,
        };
        VkVideoEncodeH265RateControlLayerInfoKHR h265_rcl = {
            .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H265_RATE_CONTROL_LAYER_INFO_KHR,
        };
        VkVideoEncodeRateControlLayerInfoKHR rcl = {
            .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_RATE_CONTROL_LAYER_INFO_KHR,
            .pNext = (s->codec_id == 2) ? (void *)&h265_rcl : (void *)&h264_rcl,
            .averageBitrate = (uint64_t)s->kbps * 1000ull,
            .maxBitrate = (uint64_t)s->kbps * 1000ull,
            .frameRateNumerator = (uint32_t)s->fps,
            .frameRateDenominator = 1,
        };
        VkVideoEncodeH264RateControlInfoKHR h264_rc = {
            .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_RATE_CONTROL_INFO_KHR,
            .gopFrameCount = s->intra_refresh_active ? 0u : (uint32_t)(s->fps * 4),
            .idrPeriod = s->intra_refresh_active ? 0u : (uint32_t)(s->fps * 4),
            .consecutiveBFrameCount = 0,
            .temporalLayerCount = 1,
        };
        VkVideoEncodeH265RateControlInfoKHR h265_rc = {
            .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H265_RATE_CONTROL_INFO_KHR,
            .gopFrameCount = s->intra_refresh_active ? 0u : (uint32_t)(s->fps * 4),
            .idrPeriod = s->intra_refresh_active ? 0u : (uint32_t)(s->fps * 4),
            .consecutiveBFrameCount = 0,
            .subLayerCount = 1,
        };
        VkVideoEncodeRateControlInfoKHR rc = {
            .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_RATE_CONTROL_INFO_KHR,
            .pNext = (s->codec_id == 2) ? (void *)&h265_rc : (void *)&h264_rc,
            .rateControlMode = VK_VIDEO_ENCODE_RATE_CONTROL_MODE_CBR_BIT_KHR,
            .layerCount = 1,
            .pLayers = &rcl,
            .virtualBufferSizeInMs = 100,
            .initialVirtualBufferSizeInMs = 50,
        };
        VkVideoEncodeQualityLevelInfoKHR ql_ctrl = {
            .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_QUALITY_LEVEL_INFO_KHR,
            .pNext = &rc,
            .qualityLevel = 0,
        };
        VkVideoCodingControlFlagsKHR cflags = VK_VIDEO_CODING_CONTROL_ENCODE_RATE_CONTROL_BIT_KHR;
        if (!s->dpb_valid) cflags |= VK_VIDEO_CODING_CONTROL_RESET_BIT_KHR;
        const int set_ql = s->quality_level_supported && !s->quality_level_set;
        if (set_ql) cflags |= VK_VIDEO_CODING_CONTROL_ENCODE_QUALITY_LEVEL_BIT_KHR;
        VkVideoCodingControlInfoKHR cci = {
            .sType = VK_STRUCTURE_TYPE_VIDEO_CODING_CONTROL_INFO_KHR,
            .pNext = set_ql ? (void *)&ql_ctrl : (void *)&rc,
            .flags = cflags,
        };
        s->cmd_control_vc(sl->enc_cb, &cci);
        s->quality_level_set = s->quality_level_set || set_ql;
        s->rc_dirty = 0;
    }

    s->cmd_begin_qp(sl->enc_cb, sl->query_pool, 0, 0);

    // Initialize only the active codec's slice, reference list, and picture structs.
    union {
        struct {
            StdVideoEncodeH264SliceHeader slice_hdr;
            VkVideoEncodeH264NaluSliceInfoKHR slice_info;
            StdVideoEncodeH264ReferenceListsInfo reflists;
            StdVideoEncodeH264PictureInfo std_pic;
            VkVideoEncodeH264PictureInfoKHR pic;
        } h264;
        struct {
            StdVideoEncodeH265SliceSegmentHeader slice_hdr;
            VkVideoEncodeH265NaluSliceSegmentInfoKHR slice_info;
            StdVideoEncodeH265ReferenceListsInfo reflists;
            StdVideoH265ShortTermRefPicSet st_rps;
            StdVideoEncodeH265PictureInfo std_pic;
            VkVideoEncodeH265PictureInfoKHR pic;
        } h265;
    } pic_u;
    void *codec_pic_ptr;
    if (s->codec_id == 2) {
        pic_u.h265.slice_hdr = (StdVideoEncodeH265SliceSegmentHeader){
            .flags = {
                .first_slice_segment_in_pic_flag = 1,
                .slice_sao_luma_flag = 0,
                .slice_sao_chroma_flag = 0,
            },
            .slice_type = is_idr ? STD_VIDEO_H265_SLICE_TYPE_I : STD_VIDEO_H265_SLICE_TYPE_P,
            .MaxNumMergeCand = 5,
        };
        pic_u.h265.slice_info = (VkVideoEncodeH265NaluSliceSegmentInfoKHR){
            .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H265_NALU_SLICE_SEGMENT_INFO_KHR,
            .pStdSliceSegmentHeader = &pic_u.h265.slice_hdr,
        };
        pic_u.h265.reflists = (StdVideoEncodeH265ReferenceListsInfo){0};
        memset(pic_u.h265.reflists.RefPicList0, STD_VIDEO_H265_NO_REFERENCE_PICTURE, sizeof(pic_u.h265.reflists.RefPicList0));
        memset(pic_u.h265.reflists.RefPicList1, STD_VIDEO_H265_NO_REFERENCE_PICTURE, sizeof(pic_u.h265.reflists.RefPicList1));
        if (!is_idr) {
            pic_u.h265.reflists.num_ref_idx_l0_active_minus1 = 0;
            pic_u.h265.reflists.RefPicList0[0] = (uint8_t)ref_slot;
        }
        pic_u.h265.st_rps = (StdVideoH265ShortTermRefPicSet){
            .num_negative_pics = 1,
            .num_positive_pics = 0,
            .used_by_curr_pic_flag = 1,
            .used_by_curr_pic_s0_flag = 1,
            .delta_poc_s0_minus1 = {0},
        };
        pic_u.h265.std_pic = (StdVideoEncodeH265PictureInfo){
            .flags = {
                .is_reference = 1u,
                .IrapPicFlag = is_idr ? 1u : 0u,
                .pic_output_flag = 1u,
                .short_term_ref_pic_set_sps_flag = 0u,
            },
            .pic_type = is_idr ? STD_VIDEO_H265_PICTURE_TYPE_IDR : STD_VIDEO_H265_PICTURE_TYPE_P,
            .sps_video_parameter_set_id = 0,
            .pps_seq_parameter_set_id = 0,
            .pps_pic_parameter_set_id = 0,
            .short_term_ref_pic_set_idx = 0,
            .PicOrderCntVal = poc,
            .TemporalId = 0,
            .pRefLists = &pic_u.h265.reflists,
            .pShortTermRefPicSet = &pic_u.h265.st_rps,
        };
        pic_u.h265.pic = (VkVideoEncodeH265PictureInfoKHR){
            .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H265_PICTURE_INFO_KHR,
            .naluSliceSegmentEntryCount = 1,
            .pNaluSliceSegmentEntries = &pic_u.h265.slice_info,
            .pStdPictureInfo = &pic_u.h265.std_pic,
        };
        codec_pic_ptr = &pic_u.h265.pic;
    } else {
        pic_u.h264.slice_hdr = (StdVideoEncodeH264SliceHeader){
            .slice_type = is_idr ? STD_VIDEO_H264_SLICE_TYPE_I : STD_VIDEO_H264_SLICE_TYPE_P,
            .disable_deblocking_filter_idc = STD_VIDEO_H264_DISABLE_DEBLOCKING_FILTER_IDC_DISABLED,
        };
        pic_u.h264.slice_info = (VkVideoEncodeH264NaluSliceInfoKHR){
            .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_NALU_SLICE_INFO_KHR,
            .pStdSliceHeader = &pic_u.h264.slice_hdr,
        };
        pic_u.h264.reflists = (StdVideoEncodeH264ReferenceListsInfo){0};
        memset(pic_u.h264.reflists.RefPicList0, STD_VIDEO_H264_NO_REFERENCE_PICTURE, sizeof(pic_u.h264.reflists.RefPicList0));
        memset(pic_u.h264.reflists.RefPicList1, STD_VIDEO_H264_NO_REFERENCE_PICTURE, sizeof(pic_u.h264.reflists.RefPicList1));
        if (!is_idr) {
            pic_u.h264.reflists.num_ref_idx_l0_active_minus1 = 0;
            pic_u.h264.reflists.RefPicList0[0] = (uint8_t)ref_slot;
        }
        pic_u.h264.std_pic = (StdVideoEncodeH264PictureInfo){
            .flags = {
                .IdrPicFlag = is_idr ? 1u : 0u,
                .is_reference = 1u,
            },
            .seq_parameter_set_id = 0,
            .pic_parameter_set_id = 0,
            .idr_pic_id = is_idr ? (s->idr_pic_id++) : 0u,
            .primary_pic_type = is_idr ? STD_VIDEO_H264_PICTURE_TYPE_IDR : STD_VIDEO_H264_PICTURE_TYPE_P,
            .frame_num = fn,
            .PicOrderCnt = (int32_t)(fn * 2u),
            .pRefLists = &pic_u.h264.reflists,
        };
        pic_u.h264.pic = (VkVideoEncodeH264PictureInfoKHR){
            .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_PICTURE_INFO_KHR,
            .naluSliceEntryCount = 1,
            .pNaluSliceEntries = &pic_u.h264.slice_info,
            .pStdPictureInfo = &pic_u.h264.std_pic,
        };
        codec_pic_ptr = &pic_u.h264.pic;
    }

    uint32_t ir_idx = (s->ir_cycle > 0 && s->gop_count > 0) ? ((s->gop_count - 1u) % s->ir_cycle) : 0u;
    VkVideoEncodeIntraRefreshInfoKHR ir_info = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_INTRA_REFRESH_INFO_KHR,
        .intraRefreshCycleDuration = s->ir_cycle,
        .intraRefreshIndex = ir_idx,
    };
    VkVideoReferenceIntraRefreshInfoKHR ref_ir = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_REFERENCE_INTRA_REFRESH_INFO_KHR,
        .dirtyIntraRefreshRegions = s->prev_dirty_regions,
    };
    int use_ir_frame = (s->intra_refresh_active && !is_idr && s->ir_cycle > 0);
    if (use_ir_frame) {
        ir_info.pNext = codec_pic_ptr;
        ref_slot_info.pNext = &ref_ir;
        ref_ir.pNext = ref_dpb_ptr;
    }

    VkVideoEncodeInfoKHR enc_info = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_INFO_KHR,
        .pNext = use_ir_frame ? (void *)&ir_info : codec_pic_ptr,
        .dstBuffer = sl->bs_buf,
        .dstBufferOffset = 0,
        .dstBufferRange = s->bs_alloc_size,
        .srcPictureResource = src_pic,
        .pSetupReferenceSlot = &setup_slot,
        .referenceSlotCount = is_idr ? 0u : 1u,
        .pReferenceSlots = is_idr ? NULL : &ref_slot_info,
    };
    s->cmd_encode(sl->enc_cb, &enc_info);
    s->cmd_end_qp(sl->enc_cb, sl->query_pool, 0);

    VkVideoEndCodingInfoKHR vend = {.sType = VK_STRUCTURE_TYPE_VIDEO_END_CODING_INFO_KHR};
    s->cmd_end_vc(sl->enc_cb, &vend);

    VkResult end_rc = s->end_cb(sl->enc_cb);
    if (end_rc != VK_SUCCESS) {
        snprintf(error, 256, "vkEndCommandBuffer(enc codec=%d) failed: %d", s->codec_id, (int)end_rc);
        return -1;
    }

    if (s->queue_submit2) {
        VkSemaphoreSubmitInfo wait_si = {
            .sType = VK_STRUCTURE_TYPE_SEMAPHORE_SUBMIT_INFO,
            .semaphore = sl->comp_done_sem,
            .stageMask = VK_PIPELINE_STAGE_2_VIDEO_ENCODE_BIT_KHR,
        };
        VkCommandBufferSubmitInfo cb_si = {
            .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_SUBMIT_INFO,
            .commandBuffer = sl->enc_cb,
        };
        VkSubmitInfo2 sub2 = {
            .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO_2,
            .waitSemaphoreInfoCount = wait_comp ? 1u : 0u,
            .pWaitSemaphoreInfos = wait_comp ? &wait_si : NULL,
            .commandBufferInfoCount = 1,
            .pCommandBufferInfos = &cb_si,
        };
        if (s->queue_submit2(s->enc_queue, 1, &sub2, sl->enc_fence) != VK_SUCCESS) {
            snprintf(error, 256, "vkQueueSubmit2(enc) failed");
            return -1;
        }
    } else {
        VkPipelineStageFlags wait_stage = VK_PIPELINE_STAGE_ALL_COMMANDS_BIT;
        VkSubmitInfo sub = {
            .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
            .waitSemaphoreCount = wait_comp ? 1u : 0u,
            .pWaitSemaphores = wait_comp ? &sl->comp_done_sem : NULL,
            .pWaitDstStageMask = wait_comp ? &wait_stage : NULL,
            .commandBufferCount = 1,
            .pCommandBuffers = &sl->enc_cb,
        };
        if (s->queue_submit(s->enc_queue, 1, &sub, sl->enc_fence) != VK_SUCCESS) {
            snprintf(error, 256, "vkQueueSubmit(enc) failed");
            return -1;
        }
    }

    sl->enc_in_flight = 1;
    sl->enc_is_idr = is_idr;
    sl->enc_pts = s->pts++;
    s->dpb_valid = 1;
    s->cached_valid = 1;
    s->last_slot = slot;
    s->last_was_idr = is_idr;
    if (is_idr) {
        s->prev_dirty_regions = 0;
    } else if (use_ir_frame) {
        s->prev_dirty_regions = (ir_idx + 1u < s->ir_cycle) ? (s->ir_cycle - 1u - ir_idx) : 0u;
    } else {
        s->prev_dirty_regions = 0;
    }
    s->frame_num = is_idr ? 1u : (s->frame_num + 1u);
    s->gop_count = is_idr ? 1u : (s->gop_count + 1u);
    return 0;
}

int pico_vkraw_wait_compute(PicoVkRaw *s, uint32_t slot) {
    if (!s || slot >= VKRAW_SLOTS) return -1;
    RawFrameSlot *sl = &s->slots[slot];
    if (!sl->comp_submitted) return 0;
    if (s->wait_fences(s->dev, 1, &sl->comp_fence, VK_TRUE, UINT64_MAX) != VK_SUCCESS) {
        return -1;
    }
    sl->comp_submitted = 0;
    return 1;
}

uint32_t pico_vkraw_next_slot(const PicoVkRaw *s) {
    return s ? (s->slot_idx & 1u) : 0u;
}

uint32_t pico_vkraw_last_slot(const PicoVkRaw *s) {
    return s ? (s->last_slot & 1u) : 0u;
}

int pico_vkraw_has_inflight(const PicoVkRaw *s) {
    if (!s) return 0;
    return (s->slots[0].enc_in_flight || s->slots[1].enc_in_flight) ? 1 : 0;
}

int pico_vkraw_flush(PicoVkRaw *s, const uint8_t **data, int64_t *pts, char *error) {
    if (!s || !data || !pts) { snprintf(error, 256, "invalid args"); return -1; }
    uint32_t oldest = s->slot_idx & 1u;
    if (s->slots[oldest].enc_in_flight) return harvest_slot(s, oldest, data, pts, error);
    uint32_t other = oldest ^ 1u;
    if (s->slots[other].enc_in_flight) return harvest_slot(s, other, data, pts, error);
    return 0;
}

int pico_vkraw_encode_dmabuf(PicoVkRaw *s, unsigned num_planes,
                             const int fds[4], const unsigned strides[4],
                             const unsigned offsets[4], unsigned src_w, unsigned src_h,
                             uint32_t drm_fourcc, uint64_t modifier, int kbps, int idr,
                             const uint8_t **data, int64_t *pts, char *error,
                             const uint32_t *damage_groups) {
    if (!s || !fds || !strides || !offsets) { snprintf(error, 256, "invalid args"); return -1; }
    if (kbps > 0 && kbps != s->kbps) { s->kbps = kbps; s->rc_dirty = 1; }
    RawDmabufEntry *src = raw_import_dmabuf(s, num_planes, fds, strides, offsets, src_w, src_h, drm_fourcc, modifier, error);
    if (!src) return -1;

    uint32_t slot = s->slot_idx & 1u;
    RawFrameSlot *sl = &s->slots[slot];
    // Wait on this slot's previous compute/encode only before reusing it.
    if (sl->enc_in_flight) {
        if (s->wait_fences(s->dev, 1, &sl->enc_fence, VK_TRUE, UINT64_MAX) != VK_SUCCESS) {
            snprintf(error, 256, "vkWaitForFences(slot enc reuse) failed");
            return -1;
        }
        sl->enc_in_flight = 0;
    }
    if (sl->comp_submitted) {
        s->wait_fences(s->dev, 1, &sl->comp_fence, VK_TRUE, UINT64_MAX);
        sl->comp_submitted = 0;
    }

    uint32_t cache_idx = (uint32_t)(src - s->dmabuf_cache);
    if (sl->bound_src_view[cache_idx] != src->view) {
        VkDescriptorImageInfo si = {.sampler = s->sampler, .imageView = src->view, .imageLayout = VK_IMAGE_LAYOUT_GENERAL};
        VkWriteDescriptorSet w0 = {.sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, .dstSet = sl->ds[cache_idx], .dstBinding = 0, .descriptorCount = 1, .descriptorType = VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, .pImageInfo = &si};
        s->update_ds(s->dev, 1, &w0, 0, NULL);
        sl->bound_src_view[cache_idx] = src->view;
    }

    int wait_acq = 0;
    if (sl->acquire_sem && s->import_sem_fd) {
        struct pico_vkraw_export_sync_file ex = {.flags = PICO_RAW_DMA_BUF_SYNC_READ, .fd = -1};
        if (ioctl(fds[0], PICO_RAW_DMA_BUF_IOCTL_EXPORT_SYNC_FILE, &ex) == 0 && ex.fd >= 0) {
            VkImportSemaphoreFdInfoKHR imp = {
                .sType = VK_STRUCTURE_TYPE_IMPORT_SEMAPHORE_FD_INFO_KHR,
                .semaphore = sl->acquire_sem,
                .flags = VK_SEMAPHORE_IMPORT_TEMPORARY_BIT,
                .handleType = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT,
                .fd = ex.fd,
            };
            if (s->import_sem_fd(s->dev, &imp) == VK_SUCCESS) wait_acq = 1;
            else close(ex.fd);
        }
    }

    s->reset_fences(s->dev, 1, &sl->comp_fence);
    s->reset_cb(sl->comp_cb, 0);
    VkCommandBufferBeginInfo bi = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO, .flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT};
    s->begin_cb(sl->comp_cb, &bi);
    if (s->cmd_barrier2) {
        VkImageMemoryBarrier2 b2[2] = {
            {
                .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
                .srcStageMask = VK_PIPELINE_STAGE_2_NONE,
                .dstStageMask = VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
                .dstAccessMask = VK_ACCESS_2_SHADER_READ_BIT,
                .oldLayout = src->layout,
                .newLayout = VK_IMAGE_LAYOUT_GENERAL,
                .srcQueueFamilyIndex = VK_QUEUE_FAMILY_FOREIGN_EXT,
                .dstQueueFamilyIndex = s->comp_qf,
                .image = src->image,
                .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
            },
            {
                .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
                .srcStageMask = VK_PIPELINE_STAGE_2_NONE,
                .dstStageMask = VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
                .dstAccessMask = VK_ACCESS_2_SHADER_WRITE_BIT,
                .oldLayout = sl->src_layout,
                .newLayout = VK_IMAGE_LAYOUT_GENERAL,
                .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                .image = sl->src_img,
                .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
            },
        };
        VkDependencyInfo dep = {
            .sType = VK_STRUCTURE_TYPE_DEPENDENCY_INFO,
            .imageMemoryBarrierCount = 2,
            .pImageMemoryBarriers = b2,
        };
        s->cmd_barrier2(sl->comp_cb, &dep);
    } else {
        VkImageMemoryBarrier bars[2] = {
            {
                .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                .dstAccessMask = VK_ACCESS_SHADER_READ_BIT,
                .oldLayout = src->layout,
                .newLayout = VK_IMAGE_LAYOUT_GENERAL,
                .srcQueueFamilyIndex = VK_QUEUE_FAMILY_FOREIGN_EXT,
                .dstQueueFamilyIndex = s->comp_qf,
                .image = src->image,
                .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
            },
            {
                .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                .dstAccessMask = VK_ACCESS_SHADER_WRITE_BIT,
                .oldLayout = sl->src_layout,
                .newLayout = VK_IMAGE_LAYOUT_GENERAL,
                .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                .image = sl->src_img,
                .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
            },
        };
        s->cmd_barrier(sl->comp_cb, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, 0, 0, NULL, 0, NULL, 2, bars);
    }
    s->cmd_bind_pipe(sl->comp_cb, VK_PIPELINE_BIND_POINT_COMPUTE, s->pipe);
    s->cmd_bind_ds(sl->comp_cb, VK_PIPELINE_BIND_POINT_COMPUTE, s->pl, 0, 1, &sl->ds[cache_idx], 0, NULL);
    RawPushParams push = {
        .dst_w = s->active_w,
        .dst_h = s->active_h,
        .padded_w = s->coded_w,
        .padded_h = s->coded_h,
        .rotation = s->rotation,
        .swap_rb = 0,
        .limited = 1,
        .src_w = src->w,
        .src_h = src->h,
    };
    s->cmd_push(sl->comp_cb, s->pl, VK_SHADER_STAGE_COMPUTE_BIT, 0, sizeof(push), &push);
    const uint32_t full_x = (s->coded_w + 63u) / 64u;
    const uint32_t full_y = (s->coded_h + 7u) / 8u;
    const int use_partial = damage_groups && s->cmd_dispatch_base && sl->src_initialized
        && s->rotation == 0 && src_w == s->active_w && src_h == s->active_h
        && damage_groups[2] > 0 && damage_groups[3] > 0
        && damage_groups[0] <= full_x && damage_groups[2] <= full_x - damage_groups[0]
        && damage_groups[1] <= full_y && damage_groups[3] <= full_y - damage_groups[1];
    if (use_partial) {
        s->cmd_dispatch_base(sl->comp_cb, damage_groups[0], damage_groups[1], 0,
                             damage_groups[2], damage_groups[3], 1);
    } else {
        s->cmd_dispatch(sl->comp_cb, full_x, full_y, 1);
        sl->src_initialized = 1;
    }
    if (s->cmd_barrier2) {
        VkImageMemoryBarrier2 rel2 = {
            .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
            .srcStageMask = VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
            .srcAccessMask = VK_ACCESS_2_SHADER_READ_BIT,
            .dstStageMask = VK_PIPELINE_STAGE_2_NONE,
            .oldLayout = VK_IMAGE_LAYOUT_GENERAL,
            .newLayout = VK_IMAGE_LAYOUT_GENERAL,
            .srcQueueFamilyIndex = s->comp_qf,
            .dstQueueFamilyIndex = VK_QUEUE_FAMILY_FOREIGN_EXT,
            .image = src->image,
            .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
        };
        VkDependencyInfo dep = {
            .sType = VK_STRUCTURE_TYPE_DEPENDENCY_INFO,
            .imageMemoryBarrierCount = 1,
            .pImageMemoryBarriers = &rel2,
        };
        s->cmd_barrier2(sl->comp_cb, &dep);
    } else {
        VkImageMemoryBarrier rel = {
            .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
            .srcAccessMask = VK_ACCESS_SHADER_READ_BIT,
            .oldLayout = VK_IMAGE_LAYOUT_GENERAL,
            .newLayout = VK_IMAGE_LAYOUT_GENERAL,
            .srcQueueFamilyIndex = s->comp_qf,
            .dstQueueFamilyIndex = VK_QUEUE_FAMILY_FOREIGN_EXT,
            .image = src->image,
            .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
        };
        s->cmd_barrier(sl->comp_cb, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, 0, 0, NULL, 0, NULL, 1, &rel);
    }
    src->layout = VK_IMAGE_LAYOUT_GENERAL;
    sl->src_layout = VK_IMAGE_LAYOUT_GENERAL;
    s->end_cb(sl->comp_cb);

    VkPipelineStageFlags ws = VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT;
    VkSubmitInfo sub = {
        .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
        .waitSemaphoreCount = wait_acq ? 1u : 0u,
        .pWaitSemaphores = wait_acq ? &sl->acquire_sem : NULL,
        .pWaitDstStageMask = wait_acq ? &ws : NULL,
        .commandBufferCount = 1,
        .pCommandBuffers = &sl->comp_cb,
        .signalSemaphoreCount = 1,
        .pSignalSemaphores = &sl->comp_done_sem,
    };
    if (s->queue_submit(s->comp_queue, 1, &sub, sl->comp_fence) != VK_SUCCESS) {
        snprintf(error, 256, "vkQueueSubmit(comp) failed");
        return -1;
    }
    sl->comp_submitted = 1;

    if (submit_encode_slot(s, slot, idr, 1, error) < 0) {
        return -1;
    }
    s->slot_idx = (slot + 1u) & 1u;

    if (s->async_mode) {
        uint32_t prev = slot ^ 1u;
        if (s->slots[prev].enc_in_flight) {
            return harvest_slot(s, prev, data, pts, error);
        }
        return 0;
    }
    return harvest_slot(s, slot, data, pts, error);
}

int pico_vkraw_repeat_cached(PicoVkRaw *s, int idr, const uint8_t **data, int64_t *pts, char *error) {
    if (!s || !s->cached_valid) { snprintf(error, 256, "no cached frame"); return -1; }
    uint32_t slot = s->last_slot;
    RawFrameSlot *sl = &s->slots[slot];
    if (sl->enc_in_flight) {
        if (s->wait_fences(s->dev, 1, &sl->enc_fence, VK_TRUE, UINT64_MAX) != VK_SUCCESS) {
            snprintf(error, 256, "vkWaitForFences(cached) failed");
            return -1;
        }
        sl->enc_in_flight = 0;
    }
    if (submit_encode_slot(s, slot, idr, 0, error) < 0) return -1;
    return harvest_slot(s, slot, data, pts, error);
}
