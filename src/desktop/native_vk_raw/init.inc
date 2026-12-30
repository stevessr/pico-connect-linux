// Included by native_vk_raw.c.
PicoVkRaw *pico_vkraw_open(const char *drm_node, unsigned w, unsigned h, unsigned pad,
                           unsigned rotation, int codec_id, int fps, int kbps, int p010,
                           int async_mode, int intra_refresh, char *error) {
    if ((codec_id != 1 && codec_id != 2) || (p010 && codec_id != 2)) {
        snprintf(error, 256, "unsupported raw Vulkan Video codec=%d p010=%d", codec_id, p010);
        return NULL;
    }
    PicoVkRaw *s = calloc(1, sizeof(*s));
    if (!s) { snprintf(error, 256, "oom"); return NULL; }
    s->codec_id = codec_id;
    s->p010 = p010 ? 1 : 0;
    s->pic_fmt = s->p010 ? VK_FORMAT_G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16 : VK_FORMAT_G8_B8R8_2PLANE_420_UNORM;
    s->y_fmt = s->p010 ? VK_FORMAT_R16_UNORM : VK_FORMAT_R8_UNORM;
    s->uv_fmt = s->p010 ? VK_FORMAT_R16G16_UNORM : VK_FORMAT_R8G8_UNORM;
    s->fps = fps > 0 ? fps : 60;
    s->kbps = kbps > 0 ? kbps : 20000;
    s->rc_dirty = 1;
    s->rotation = rotation & 3u;
    s->active_w = w;
    s->active_h = h;
    s->out_w = w + pad;
    s->out_h = h;
    s->coded_w = (unsigned)align_up(s->out_w, 16);
    s->coded_h = (unsigned)align_up(s->out_h, 16);
    if (async_mode == 0 || async_mode == 1) {
        s->async_mode = async_mode;
    } else {
        const char *async_env = getenv("PICO_VKRAW_ASYNC");
        s->async_mode = (async_env && strcmp(async_env, "1") == 0) ? 1 : 0;
    }

    int64_t target_maj = -1, target_min = -1;
    if (drm_node && drm_node[0]) {
        struct stat st;
        if (stat(drm_node, &st) == 0) {
            target_maj = (int64_t)major(st.st_rdev);
            target_min = (int64_t)minor(st.st_rdev);
        }
    }

    s->loader = dlopen("libvulkan.so.1", RTLD_NOW | RTLD_LOCAL);
    if (!s->loader) s->loader = dlopen("libvulkan.so", RTLD_NOW | RTLD_LOCAL);
    if (!s->loader) { snprintf(error, 256, "libvulkan.so.1 unavailable"); goto fail; }
    s->gipa = (PFN_vkGetInstanceProcAddr)dlsym(s->loader, "vkGetInstanceProcAddr");
    if (!s->gipa) { snprintf(error, 256, "missing vkGetInstanceProcAddr"); goto fail; }

    PFN_vkCreateInstance create_inst = (PFN_vkCreateInstance)s->gipa(NULL, "vkCreateInstance");
    if (!create_inst) { snprintf(error, 256, "missing vkCreateInstance"); goto fail; }
    VkApplicationInfo app = {
        .sType = VK_STRUCTURE_TYPE_APPLICATION_INFO,
        .pApplicationName = "pico-connect-linux",
        .apiVersion = VK_API_VERSION_1_3,
    };
    const char *inst_exts[] = {VK_KHR_GET_PHYSICAL_DEVICE_PROPERTIES_2_EXTENSION_NAME};
    VkInstanceCreateInfo ici = {
        .sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
        .pApplicationInfo = &app,
        .enabledExtensionCount = 1,
        .ppEnabledExtensionNames = inst_exts,
    };
    if (create_inst(&ici, NULL, &s->inst) != VK_SUCCESS) {
        snprintf(error, 256, "vkCreateInstance failed");
        goto fail;
    }

#define ILOAD(sym) (PFN_##sym)s->gipa(s->inst, #sym)
    s->destroy_inst = (PFN_vkDestroyInstance)s->gipa(s->inst, "vkDestroyInstance");
    s->gdpa = (PFN_vkGetDeviceProcAddr)s->gipa(s->inst, "vkGetDeviceProcAddr");
    s->get_fmt_props2 = ILOAD(vkGetPhysicalDeviceFormatProperties2);
    PFN_vkEnumeratePhysicalDevices enum_pd = ILOAD(vkEnumeratePhysicalDevices);
    PFN_vkGetPhysicalDeviceProperties2 get_props2 = ILOAD(vkGetPhysicalDeviceProperties2);
    PFN_vkGetPhysicalDeviceFeatures2 get_feats2 = ILOAD(vkGetPhysicalDeviceFeatures2);
    PFN_vkGetPhysicalDeviceQueueFamilyProperties2 get_qf2 = ILOAD(vkGetPhysicalDeviceQueueFamilyProperties2);
    PFN_vkGetPhysicalDeviceMemoryProperties get_mp = ILOAD(vkGetPhysicalDeviceMemoryProperties);
    PFN_vkEnumerateDeviceExtensionProperties enum_ext = ILOAD(vkEnumerateDeviceExtensionProperties);
    PFN_vkCreateDevice create_dev = ILOAD(vkCreateDevice);
    PFN_vkGetPhysicalDeviceVideoCapabilitiesKHR get_vid_caps = ILOAD(vkGetPhysicalDeviceVideoCapabilitiesKHR);
    if (!enum_pd || !get_props2 || !get_feats2 || !get_qf2 || !get_mp || !enum_ext || !create_dev || !get_vid_caps || !s->gdpa) {
        snprintf(error, 256, "missing Vulkan 1.3 video instance procs");
        goto fail;
    }
#undef ILOAD

    const char *codec_ext = (s->codec_id == 2)
        ? VK_KHR_VIDEO_ENCODE_H265_EXTENSION_NAME
        : VK_KHR_VIDEO_ENCODE_H264_EXTENSION_NAME;
    VkVideoCodecOperationFlagBitsKHR codec_op = (s->codec_id == 2)
        ? VK_VIDEO_CODEC_OPERATION_ENCODE_H265_BIT_KHR
        : VK_VIDEO_CODEC_OPERATION_ENCODE_H264_BIT_KHR;

    uint32_t pd_count = 0;
    if (enum_pd(s->inst, &pd_count, NULL) != VK_SUCCESS || pd_count == 0) {
        snprintf(error, 256, "no Vulkan physical devices");
        goto fail;
    }
    VkPhysicalDevice *pds = calloc(pd_count, sizeof(*pds));
    enum_pd(s->inst, &pd_count, pds);

    int use_ir = 0;
    const char *ir_env = getenv("PICO_INTRA_REFRESH");
    int want_ir = ir_env
        ? (strcmp(ir_env, "0") != 0)
        : ((intra_refresh == 0 || intra_refresh == 1) ? (intra_refresh != 0) : 1);
    VkVideoEncodeIntraRefreshModeFlagBitsKHR ir_mode = VK_VIDEO_ENCODE_INTRA_REFRESH_MODE_NONE_KHR;

    for (uint32_t i = 0; i < pd_count; i++) {
        uint32_t ec = 0;
        enum_ext(pds[i], NULL, &ec, NULL);
        VkExtensionProperties *ep = calloc(ec ? ec : 1, sizeof(*ep));
        enum_ext(pds[i], NULL, &ec, ep);
        int ok = has_ext(ep, ec, VK_KHR_VIDEO_QUEUE_EXTENSION_NAME)
            && has_ext(ep, ec, VK_KHR_VIDEO_ENCODE_QUEUE_EXTENSION_NAME)
            && has_ext(ep, ec, codec_ext)
            && has_ext(ep, ec, VK_EXT_EXTERNAL_MEMORY_DMA_BUF_EXTENSION_NAME)
            && has_ext(ep, ec, VK_EXT_IMAGE_DRM_FORMAT_MODIFIER_EXTENSION_NAME)
            && has_ext(ep, ec, VK_EXT_QUEUE_FAMILY_FOREIGN_EXTENSION_NAME)
            && has_ext(ep, ec, VK_KHR_EXTERNAL_SEMAPHORE_FD_EXTENSION_NAME);
        if (ok && target_maj >= 0 && has_ext(ep, ec, VK_EXT_PHYSICAL_DEVICE_DRM_EXTENSION_NAME)) {
            VkPhysicalDeviceDrmPropertiesEXT drm_p = {.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRM_PROPERTIES_EXT};
            VkPhysicalDeviceProperties2 p2 = {.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2, .pNext = &drm_p};
            get_props2(pds[i], &p2);
            if (!drm_p.hasRender || drm_p.renderMajor != target_maj || drm_p.renderMinor != target_min) {
                ok = 0;
            }
        }
        if (ok) {
            s->phys = pds[i];
            use_ir = want_ir && has_ext(ep, ec, VK_KHR_VIDEO_ENCODE_INTRA_REFRESH_EXTENSION_NAME);
            free(ep);
            break;
        }
        free(ep);
    }
    free(pds);
    if (!s->phys) {
        snprintf(error, 256, "no matching GPU with raw %s", codec_ext);
        goto fail;
    }

    get_mp(s->phys, &s->mem_props);

    uint32_t qfc = 0;
    get_qf2(s->phys, &qfc, NULL);
    VkQueueFamilyProperties2 *qfp = calloc(qfc, sizeof(*qfp));
    VkQueueFamilyVideoPropertiesKHR *qvp = calloc(qfc, sizeof(*qvp));
    for (uint32_t i = 0; i < qfc; i++) {
        qvp[i].sType = VK_STRUCTURE_TYPE_QUEUE_FAMILY_VIDEO_PROPERTIES_KHR;
        qfp[i].sType = VK_STRUCTURE_TYPE_QUEUE_FAMILY_PROPERTIES_2;
        qfp[i].pNext = &qvp[i];
    }
    get_qf2(s->phys, &qfc, qfp);
    int comp_idx = -1, enc_idx = -1;
    // Prefer dedicated async compute queue family when exposed.
    for (uint32_t i = 0; i < qfc; i++) {
        VkQueueFlags fl = qfp[i].queueFamilyProperties.queueFlags;
        if (comp_idx < 0 && (fl & VK_QUEUE_COMPUTE_BIT) && !(fl & VK_QUEUE_GRAPHICS_BIT)) {
            comp_idx = (int)i;
        }
        if (enc_idx < 0 && (fl & VK_QUEUE_VIDEO_ENCODE_BIT_KHR)
            && (qvp[i].videoCodecOperations & codec_op)) {
            enc_idx = (int)i;
        }
    }
    if (comp_idx < 0) {
        for (uint32_t i = 0; i < qfc; i++) {
            if (qfp[i].queueFamilyProperties.queueFlags & VK_QUEUE_COMPUTE_BIT) {
                comp_idx = (int)i;
                break;
            }
        }
    }
    free(qvp);
    free(qfp);
    if (comp_idx < 0 || enc_idx < 0) {
        snprintf(error, 256, "missing compute or video encode queue family for codec=%d", s->codec_id);
        goto fail;
    }
    s->comp_qf = (uint32_t)comp_idx;
    s->enc_qf = (uint32_t)enc_idx;

    s->h264_profile = (VkVideoEncodeH264ProfileInfoKHR){
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_PROFILE_INFO_KHR,
        .stdProfileIdc = STD_VIDEO_H264_PROFILE_IDC_HIGH,
    };
    s->h265_profile = (VkVideoEncodeH265ProfileInfoKHR){
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H265_PROFILE_INFO_KHR,
        .stdProfileIdc = s->p010 ? STD_VIDEO_H265_PROFILE_IDC_MAIN_10 : STD_VIDEO_H265_PROFILE_IDC_MAIN,
    };
    // NVIDIA's Linux Vulkan Video driver runs ~2x slower (and emits larger P-frames)
    // under ULTRA_LOW_LATENCY_KHR; LOW_LATENCY_KHR matches direct CUDA NVENC throughput
    // while keeping zero reorder delay. Default comes from `src/defaults.rs` (`VKVIDEO_TUNE`);
    // override at runtime with `PICO_VKVIDEO_TUNE=ull|ll|hq|default`.
#ifndef PICO_DEFAULT_VKVIDEO_TUNE
#define PICO_DEFAULT_VKVIDEO_TUNE "ll"
#endif
    const char *tune_str = PICO_DEFAULT_VKVIDEO_TUNE;
    const char *tune_env = getenv("PICO_VKVIDEO_TUNE");
    if (tune_env) tune_str = tune_env;
    VkVideoEncodeTuningModeKHR tuning_mode = VK_VIDEO_ENCODE_TUNING_MODE_LOW_LATENCY_KHR;
    if (strcmp(tune_str, "ull") == 0) tuning_mode = VK_VIDEO_ENCODE_TUNING_MODE_ULTRA_LOW_LATENCY_KHR;
    else if (strcmp(tune_str, "ll") == 0) tuning_mode = VK_VIDEO_ENCODE_TUNING_MODE_LOW_LATENCY_KHR;
    else if (strcmp(tune_str, "hq") == 0) tuning_mode = VK_VIDEO_ENCODE_TUNING_MODE_HIGH_QUALITY_KHR;
    else if (strcmp(tune_str, "default") == 0) tuning_mode = VK_VIDEO_ENCODE_TUNING_MODE_DEFAULT_KHR;
    s->usage_info = (VkVideoEncodeUsageInfoKHR){
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_USAGE_INFO_KHR,
        .pNext = (s->codec_id == 2) ? (void *)&s->h265_profile : (void *)&s->h264_profile,
        .videoUsageHints = VK_VIDEO_ENCODE_USAGE_STREAMING_BIT_KHR,
        .videoContentHints = VK_VIDEO_ENCODE_CONTENT_RENDERED_BIT_KHR,
        .tuningMode = tuning_mode,
    };
    VkVideoComponentBitDepthFlagsKHR depth = s->p010 ? VK_VIDEO_COMPONENT_BIT_DEPTH_10_BIT_KHR : VK_VIDEO_COMPONENT_BIT_DEPTH_8_BIT_KHR;
    s->profile = (VkVideoProfileInfoKHR){
        .sType = VK_STRUCTURE_TYPE_VIDEO_PROFILE_INFO_KHR,
        .pNext = &s->usage_info,
        .videoCodecOperation = codec_op,
        .chromaSubsampling = VK_VIDEO_CHROMA_SUBSAMPLING_420_BIT_KHR,
        .lumaBitDepth = depth,
        .chromaBitDepth = depth,
    };
    s->profile_list = (VkVideoProfileListInfoKHR){
        .sType = VK_STRUCTURE_TYPE_VIDEO_PROFILE_LIST_INFO_KHR,
        .profileCount = 1,
        .pProfiles = &s->profile,
    };

    VkVideoEncodeIntraRefreshCapabilitiesKHR ir_caps = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_INTRA_REFRESH_CAPABILITIES_KHR,
    };
    VkVideoEncodeH264CapabilitiesKHR h264_caps = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_CAPABILITIES_KHR,
        .pNext = use_ir ? &ir_caps : NULL,
    };
    VkVideoEncodeH265CapabilitiesKHR h265_caps = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_H265_CAPABILITIES_KHR,
        .pNext = use_ir ? &ir_caps : NULL,
    };
    VkVideoEncodeCapabilitiesKHR enc_caps = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_CAPABILITIES_KHR,
        .pNext = (s->codec_id == 2) ? (void *)&h265_caps : (void *)&h264_caps,
    };
    VkVideoCapabilitiesKHR vcaps = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_CAPABILITIES_KHR,
        .pNext = &enc_caps,
    };
    if (get_vid_caps(s->phys, &s->profile, &vcaps) != VK_SUCCESS) {
        snprintf(error, 256, "vkGetPhysicalDeviceVideoCapabilitiesKHR(codec=%d p010=%d) failed", s->codec_id, s->p010);
        goto fail;
    }
    uint32_t gran_w = vcaps.pictureAccessGranularity.width ? vcaps.pictureAccessGranularity.width : 16;
    uint32_t gran_h = vcaps.pictureAccessGranularity.height ? vcaps.pictureAccessGranularity.height : 16;
    if (gran_w < 16) gran_w = 16;
    if (gran_h < 16) gran_h = 16;
    s->coded_w = (unsigned)align_up(s->out_w, gran_w);
    s->coded_h = (unsigned)align_up(s->out_h, gran_h);
    s->quality_level_supported = (enc_caps.maxQualityLevels > 1u) ? 1 : 0;
    s->bs_offset_align = vcaps.minBitstreamBufferOffsetAlignment ? vcaps.minBitstreamBufferOffsetAlignment : 1;
    s->bs_size_align = vcaps.minBitstreamBufferSizeAlignment ? vcaps.minBitstreamBufferSizeAlignment : 1;
    s->bs_alloc_size = align_up(VKRAW_BS_SIZE, s->bs_size_align);

    if (use_ir) {
        VkPhysicalDeviceVideoEncodeIntraRefreshFeaturesKHR ir_f = {
            .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VIDEO_ENCODE_INTRA_REFRESH_FEATURES_KHR,
        };
        VkPhysicalDeviceFeatures2 f2 = {.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2, .pNext = &ir_f};
        get_feats2(s->phys, &f2);
        if (!ir_f.videoEncodeIntraRefresh || ir_caps.maxIntraRefreshCycleDuration < 4) {
            use_ir = 0;
        } else if (ir_caps.intraRefreshModes & VK_VIDEO_ENCODE_INTRA_REFRESH_MODE_BLOCK_ROW_BASED_BIT_KHR) {
            ir_mode = VK_VIDEO_ENCODE_INTRA_REFRESH_MODE_BLOCK_ROW_BASED_BIT_KHR;
        } else if (ir_caps.intraRefreshModes & VK_VIDEO_ENCODE_INTRA_REFRESH_MODE_PER_PICTURE_PARTITION_BIT_KHR) {
            ir_mode = VK_VIDEO_ENCODE_INTRA_REFRESH_MODE_PER_PICTURE_PARTITION_BIT_KHR;
        } else if (ir_caps.intraRefreshModes & VK_VIDEO_ENCODE_INTRA_REFRESH_MODE_BLOCK_BASED_BIT_KHR) {
            ir_mode = VK_VIDEO_ENCODE_INTRA_REFRESH_MODE_BLOCK_BASED_BIT_KHR;
        } else {
            use_ir = 0;
        }
    }

    float qprio = 1.0f;
    VkDeviceQueueCreateInfo qcis[2] = {
        {.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO, .queueFamilyIndex = s->comp_qf, .queueCount = 1, .pQueuePriorities = &qprio},
        {.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO, .queueFamilyIndex = s->enc_qf, .queueCount = 1, .pQueuePriorities = &qprio},
    };
    uint32_t nq = (s->comp_qf == s->enc_qf) ? 1u : 2u;

    const char *dev_exts[14];
    uint32_t nexts = 0;
    dev_exts[nexts++] = VK_KHR_VIDEO_QUEUE_EXTENSION_NAME;
    dev_exts[nexts++] = VK_KHR_VIDEO_ENCODE_QUEUE_EXTENSION_NAME;
    dev_exts[nexts++] = codec_ext;
    dev_exts[nexts++] = VK_KHR_EXTERNAL_MEMORY_EXTENSION_NAME;
    dev_exts[nexts++] = VK_KHR_EXTERNAL_MEMORY_FD_EXTENSION_NAME;
    dev_exts[nexts++] = VK_EXT_EXTERNAL_MEMORY_DMA_BUF_EXTENSION_NAME;
    dev_exts[nexts++] = VK_EXT_IMAGE_DRM_FORMAT_MODIFIER_EXTENSION_NAME;
    dev_exts[nexts++] = VK_EXT_QUEUE_FAMILY_FOREIGN_EXTENSION_NAME;
    dev_exts[nexts++] = VK_KHR_EXTERNAL_SEMAPHORE_EXTENSION_NAME;
    dev_exts[nexts++] = VK_KHR_EXTERNAL_SEMAPHORE_FD_EXTENSION_NAME;
    if (use_ir) dev_exts[nexts++] = VK_KHR_VIDEO_ENCODE_INTRA_REFRESH_EXTENSION_NAME;

    VkPhysicalDeviceSynchronization2Features dci_sync2 = {
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SYNCHRONIZATION_2_FEATURES,
        .pNext = NULL,
        .synchronization2 = VK_TRUE,
    };
    VkPhysicalDeviceVideoEncodeIntraRefreshFeaturesKHR dci_ir = {
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VIDEO_ENCODE_INTRA_REFRESH_FEATURES_KHR,
        .pNext = &dci_sync2,
        .videoEncodeIntraRefresh = VK_TRUE,
    };
    VkDeviceCreateInfo dci = {
        .sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
        .pNext = use_ir ? (void *)&dci_ir : (void *)&dci_sync2,
        .queueCreateInfoCount = nq,
        .pQueueCreateInfos = qcis,
        .enabledExtensionCount = nexts,
        .ppEnabledExtensionNames = dev_exts,
    };
    if (create_dev(s->phys, &dci, NULL, &s->dev) != VK_SUCCESS) {
        snprintf(error, 256, "vkCreateDevice(raw vkvideo) failed");
        goto fail;
    }

#define DLOAD(field, sym) do { \
    s->field = (typeof(s->field))s->gdpa(s->dev, sym); \
    if (!s->field) { snprintf(error, 256, "missing %s", sym); goto fail; } \
} while (0)
    DLOAD(destroy_dev, "vkDestroyDevice");
    DLOAD(get_queue, "vkGetDeviceQueue");
    DLOAD(create_image, "vkCreateImage");
    DLOAD(destroy_image, "vkDestroyImage");
    DLOAD(get_img_req, "vkGetImageMemoryRequirements");
    DLOAD(get_fd_props, "vkGetMemoryFdPropertiesKHR");
    DLOAD(create_buf, "vkCreateBuffer");
    DLOAD(destroy_buf, "vkDestroyBuffer");
    DLOAD(get_buf_req, "vkGetBufferMemoryRequirements");
    DLOAD(alloc_mem, "vkAllocateMemory");
    DLOAD(free_mem, "vkFreeMemory");
    DLOAD(bind_img_mem, "vkBindImageMemory");
    DLOAD(bind_buf_mem, "vkBindBufferMemory");
    DLOAD(map_mem, "vkMapMemory");
    DLOAD(unmap_mem, "vkUnmapMemory");
    DLOAD(create_view, "vkCreateImageView");
    DLOAD(destroy_view, "vkDestroyImageView");
    DLOAD(create_sampler, "vkCreateSampler");
    DLOAD(destroy_sampler, "vkDestroySampler");
    DLOAD(create_shader, "vkCreateShaderModule");
    DLOAD(destroy_shader, "vkDestroyShaderModule");
    DLOAD(create_dsl, "vkCreateDescriptorSetLayout");
    DLOAD(destroy_dsl, "vkDestroyDescriptorSetLayout");
    DLOAD(create_dp, "vkCreateDescriptorPool");
    DLOAD(destroy_dp, "vkDestroyDescriptorPool");
    DLOAD(alloc_ds, "vkAllocateDescriptorSets");
    DLOAD(update_ds, "vkUpdateDescriptorSets");
    DLOAD(create_pl, "vkCreatePipelineLayout");
    DLOAD(destroy_pl, "vkDestroyPipelineLayout");
    DLOAD(create_pipes, "vkCreateComputePipelines");
    DLOAD(destroy_pipe, "vkDestroyPipeline");
    DLOAD(create_cp, "vkCreateCommandPool");
    DLOAD(destroy_cp, "vkDestroyCommandPool");
    DLOAD(alloc_cb, "vkAllocateCommandBuffers");
    DLOAD(reset_cb, "vkResetCommandBuffer");
    DLOAD(begin_cb, "vkBeginCommandBuffer");
    DLOAD(end_cb, "vkEndCommandBuffer");
    DLOAD(cmd_barrier, "vkCmdPipelineBarrier");
    s->cmd_barrier2 = (PFN_vkCmdPipelineBarrier2)s->gdpa(s->dev, "vkCmdPipelineBarrier2");
    DLOAD(cmd_bind_pipe, "vkCmdBindPipeline");
    DLOAD(cmd_bind_ds, "vkCmdBindDescriptorSets");
    DLOAD(cmd_push, "vkCmdPushConstants");
    DLOAD(cmd_dispatch, "vkCmdDispatch");
    s->cmd_dispatch_base = (PFN_vkCmdDispatchBase)s->gdpa(s->dev, "vkCmdDispatchBase");
    DLOAD(create_fence, "vkCreateFence");
    DLOAD(destroy_fence, "vkDestroyFence");
    DLOAD(reset_fences, "vkResetFences");
    DLOAD(wait_fences, "vkWaitForFences");
    DLOAD(create_sem, "vkCreateSemaphore");
    DLOAD(destroy_sem, "vkDestroySemaphore");
    DLOAD(import_sem_fd, "vkImportSemaphoreFdKHR");
    DLOAD(queue_submit, "vkQueueSubmit");
    s->queue_submit2 = (PFN_vkQueueSubmit2)s->gdpa(s->dev, "vkQueueSubmit2");
    DLOAD(dev_wait_idle, "vkDeviceWaitIdle");
    DLOAD(create_qp, "vkCreateQueryPool");
    DLOAD(destroy_qp, "vkDestroyQueryPool");
    DLOAD(cmd_reset_qp, "vkCmdResetQueryPool");
    DLOAD(cmd_begin_qp, "vkCmdBeginQuery");
    DLOAD(cmd_end_qp, "vkCmdEndQuery");
    DLOAD(get_qp_results, "vkGetQueryPoolResults");
    DLOAD(create_vs, "vkCreateVideoSessionKHR");
    DLOAD(destroy_vs, "vkDestroyVideoSessionKHR");
    DLOAD(get_vs_mem_req, "vkGetVideoSessionMemoryRequirementsKHR");
    DLOAD(bind_vs_mem, "vkBindVideoSessionMemoryKHR");
    DLOAD(create_vsp, "vkCreateVideoSessionParametersKHR");
    DLOAD(destroy_vsp, "vkDestroyVideoSessionParametersKHR");
    DLOAD(get_enc_vsp, "vkGetEncodedVideoSessionParametersKHR");
    DLOAD(cmd_begin_vc, "vkCmdBeginVideoCodingKHR");
    DLOAD(cmd_end_vc, "vkCmdEndVideoCodingKHR");
    DLOAD(cmd_control_vc, "vkCmdControlVideoCodingKHR");
    DLOAD(cmd_encode, "vkCmdEncodeVideoKHR");
#undef DLOAD

    s->get_queue(s->dev, s->comp_qf, 0, &s->comp_queue);
    s->get_queue(s->dev, s->enc_qf, 0, &s->enc_queue);

    VkVideoEncodeSessionIntraRefreshCreateInfoKHR vs_ir = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_ENCODE_SESSION_INTRA_REFRESH_CREATE_INFO_KHR,
        .intraRefreshMode = ir_mode,
    };
    VkVideoSessionCreateInfoKHR vsci = {
        .sType = VK_STRUCTURE_TYPE_VIDEO_SESSION_CREATE_INFO_KHR,
        .pNext = use_ir ? &vs_ir : NULL,
        .queueFamilyIndex = s->enc_qf,
        .flags = VK_VIDEO_SESSION_CREATE_ALLOW_ENCODE_PARAMETER_OPTIMIZATIONS_BIT_KHR,
        .pVideoProfile = &s->profile,
        .pictureFormat = s->pic_fmt,
        .maxCodedExtent = {s->coded_w, s->coded_h},
        .referencePictureFormat = s->pic_fmt,
        .maxDpbSlots = 2,
        .maxActiveReferencePictures = 1,
        .pStdHeaderVersion = &vcaps.stdHeaderVersion,
    };
    if (s->create_vs(s->dev, &vsci, NULL, &s->session) != VK_SUCCESS) {
        if (use_ir) {
            use_ir = 0;
            vsci.pNext = NULL;
            if (s->create_vs(s->dev, &vsci, NULL, &s->session) != VK_SUCCESS) {
                vsci.flags = 0;
                if (s->create_vs(s->dev, &vsci, NULL, &s->session) != VK_SUCCESS) {
                    snprintf(error, 256, "vkCreateVideoSessionKHR failed");
                    goto fail;
                }
            }
        } else {
            vsci.flags = 0;
            if (s->create_vs(s->dev, &vsci, NULL, &s->session) != VK_SUCCESS) {
                snprintf(error, 256, "vkCreateVideoSessionKHR failed");
                goto fail;
            }
        }
    }
    if (use_ir) {
        uint32_t cyc = (uint32_t)(s->fps / 2);
        if (cyc < 16) cyc = 16;
        if (cyc > 60) cyc = 60;
        if (cyc > ir_caps.maxIntraRefreshCycleDuration) cyc = ir_caps.maxIntraRefreshCycleDuration;
        s->ir_cycle = cyc;
        s->intra_refresh_active = 1;
    }

    uint32_t mr_count = 0;
    s->get_vs_mem_req(s->dev, s->session, &mr_count, NULL);
    if (mr_count > 0) {
        VkVideoSessionMemoryRequirementsKHR *mr = calloc(mr_count, sizeof(*mr));
        VkBindVideoSessionMemoryInfoKHR *bm = calloc(mr_count, sizeof(*bm));
        s->vs_mems = calloc(mr_count, sizeof(*s->vs_mems));
        s->vs_mem_count = mr_count;
        for (uint32_t i = 0; i < mr_count; i++) {
            mr[i].sType = VK_STRUCTURE_TYPE_VIDEO_SESSION_MEMORY_REQUIREMENTS_KHR;
        }
        s->get_vs_mem_req(s->dev, s->session, &mr_count, mr);
        for (uint32_t i = 0; i < mr_count; i++) {
            int mt = find_mem(&s->mem_props, mr[i].memoryRequirements.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
            if (mt < 0) mt = find_mem(&s->mem_props, mr[i].memoryRequirements.memoryTypeBits, 0);
            VkMemoryAllocateInfo mai = {
                .sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
                .allocationSize = mr[i].memoryRequirements.size,
                .memoryTypeIndex = (uint32_t)mt,
            };
            if (mt < 0 || s->alloc_mem(s->dev, &mai, NULL, &s->vs_mems[i]) != VK_SUCCESS) {
                free(mr); free(bm);
                snprintf(error, 256, "alloc video session mem failed");
                goto fail;
            }
            bm[i] = (VkBindVideoSessionMemoryInfoKHR){
                .sType = VK_STRUCTURE_TYPE_BIND_VIDEO_SESSION_MEMORY_INFO_KHR,
                .memoryBindIndex = mr[i].memoryBindIndex,
                .memory = s->vs_mems[i],
                .memoryOffset = 0,
                .memorySize = mr[i].memoryRequirements.size,
            };
        }
        VkResult br = s->bind_vs_mem(s->dev, s->session, mr_count, bm);
        free(mr); free(bm);
        if (br != VK_SUCCESS) {
            snprintf(error, 256, "vkBindVideoSessionMemoryKHR failed: %d", (int)br);
            goto fail;
        }
    }

    if (s->codec_id == 2) {
        if (init_h265_params(s, &h265_caps, error) < 0) goto fail;
    } else {
        if (init_h264_params(s, error) < 0) goto fail;
    }

    // Shared 2-layer DPB image.
    VkImageCreateInfo dpb_ci = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
        .pNext = &s->profile_list,
        .imageType = VK_IMAGE_TYPE_2D,
        .format = s->pic_fmt,
        .extent = {s->coded_w, s->coded_h, 1},
        .mipLevels = 1,
        .arrayLayers = 2,
        .samples = VK_SAMPLE_COUNT_1_BIT,
        .tiling = VK_IMAGE_TILING_OPTIMAL,
        .usage = VK_IMAGE_USAGE_VIDEO_ENCODE_DPB_BIT_KHR,
        .sharingMode = VK_SHARING_MODE_EXCLUSIVE,
        .initialLayout = VK_IMAGE_LAYOUT_UNDEFINED,
    };
    if (s->create_image(s->dev, &dpb_ci, NULL, &s->dpb_img) != VK_SUCCESS) {
        snprintf(error, 256, "vkCreateImage(raw DPB) failed");
        goto fail;
    }
    VkMemoryRequirements dreq = {0};
    s->get_img_req(s->dev, s->dpb_img, &dreq);
    int dmt = find_mem(&s->mem_props, dreq.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    VkMemoryAllocateInfo dmai = {.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, .allocationSize = dreq.size, .memoryTypeIndex = (uint32_t)dmt};
    if (dmt < 0 || s->alloc_mem(s->dev, &dmai, NULL, &s->dpb_mem) != VK_SUCCESS ||
        s->bind_img_mem(s->dev, s->dpb_img, s->dpb_mem, 0) != VK_SUCCESS) {
        snprintf(error, 256, "alloc/bind raw DPB failed");
        goto fail;
    }
    for (uint32_t i = 0; i < 2; i++) {
        VkImageViewCreateInfo dv = {
            .sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO, .image = s->dpb_img, .viewType = VK_IMAGE_VIEW_TYPE_2D,
            .format = s->pic_fmt, .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, i, 1},
        };
        if (s->create_view(s->dev, &dv, NULL, &s->dpb_views[i]) != VK_SUCCESS) {
            snprintf(error, 256, "vkCreateImageView(raw DPB) failed");
            goto fail;
        }
    }
    s->dpb_layout = VK_IMAGE_LAYOUT_UNDEFINED;

    // Shared compute pipeline (bgra_to_nv12_img.comp or bgra_to_p010_img.comp).
    VkSamplerCreateInfo sci = {
        .sType = VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO,
        .magFilter = VK_FILTER_LINEAR, .minFilter = VK_FILTER_LINEAR,
        .mipmapMode = VK_SAMPLER_MIPMAP_MODE_NEAREST,
        .addressModeU = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
        .addressModeV = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
        .addressModeW = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
        .maxLod = 1.0f,
    };
    if (s->create_sampler(s->dev, &sci, NULL, &s->sampler) != VK_SUCCESS) goto fail;
    VkDescriptorSetLayoutBinding bindings[3] = {
        {0, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, 1, VK_SHADER_STAGE_COMPUTE_BIT, NULL},
        {1, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, 1, VK_SHADER_STAGE_COMPUTE_BIT, NULL},
        {2, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, 1, VK_SHADER_STAGE_COMPUTE_BIT, NULL},
    };
    VkDescriptorSetLayoutCreateInfo dsl_ci = {.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO, .bindingCount = 3, .pBindings = bindings};
    if (s->create_dsl(s->dev, &dsl_ci, NULL, &s->dsl) != VK_SUCCESS) goto fail;
    VkPushConstantRange pcr = {.stageFlags = VK_SHADER_STAGE_COMPUTE_BIT, .size = sizeof(RawPushParams)};
    VkPipelineLayoutCreateInfo pl_ci = {.sType = VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO, .setLayoutCount = 1, .pSetLayouts = &s->dsl, .pushConstantRangeCount = 1, .pPushConstantRanges = &pcr};
    if (s->create_pl(s->dev, &pl_ci, NULL, &s->pl) != VK_SUCCESS) goto fail;
    VkShaderModuleCreateInfo sm_ci = {
        .sType = VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
        .codeSize = s->p010 ? sizeof(kBgToP010ImgSpv) : sizeof(kBgToNv12ImgSpv),
        .pCode = s->p010 ? kBgToP010ImgSpv : kBgToNv12ImgSpv,
    };
    if (s->create_shader(s->dev, &sm_ci, NULL, &s->shader) != VK_SUCCESS) goto fail;
    VkComputePipelineCreateInfo pipe_ci = {
        .sType = VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO,
        .flags = VK_PIPELINE_CREATE_DISPATCH_BASE_BIT,
        .stage = {.sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO, .stage = VK_SHADER_STAGE_COMPUTE_BIT, .module = s->shader, .pName = "main"},
        .layout = s->pl,
    };
    if (s->create_pipes(s->dev, VK_NULL_HANDLE, 1, &pipe_ci, NULL, &s->pipe) != VK_SUCCESS) goto fail;
    VkDescriptorPoolSize psizes[2] = {
        {VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, VKRAW_SLOTS * VKRAW_DMABUF_CACHE},
        {VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, VKRAW_SLOTS * VKRAW_DMABUF_CACHE * 2},
    };
    VkDescriptorPoolCreateInfo dp_ci = {.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO, .maxSets = VKRAW_SLOTS * VKRAW_DMABUF_CACHE, .poolSizeCount = 2, .pPoolSizes = psizes};
    if (s->create_dp(s->dev, &dp_ci, NULL, &s->dp) != VK_SUCCESS) goto fail;

    VkCommandPoolCreateInfo cp0 = {.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO, .flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT, .queueFamilyIndex = s->comp_qf};
    VkCommandPoolCreateInfo cp1 = {.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO, .flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT, .queueFamilyIndex = s->enc_qf};
    if (s->create_cp(s->dev, &cp0, NULL, &s->comp_cp) != VK_SUCCESS ||
        s->create_cp(s->dev, &cp1, NULL, &s->enc_cp) != VK_SUCCESS) goto fail;

    uint32_t qf_pair[2] = {s->comp_qf, s->enc_qf};
    for (int i = 0; i < VKRAW_SLOTS; i++) {
        RawFrameSlot *sl = &s->slots[i];
        VkImageCreateInfo src_ci = {
            .sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
            .pNext = &s->profile_list,
            .flags = VK_IMAGE_CREATE_MUTABLE_FORMAT_BIT | VK_IMAGE_CREATE_EXTENDED_USAGE_BIT,
            .imageType = VK_IMAGE_TYPE_2D,
            .format = s->pic_fmt,
            .extent = {s->coded_w, s->coded_h, 1},
            .mipLevels = 1,
            .arrayLayers = 1,
            .samples = VK_SAMPLE_COUNT_1_BIT,
            .tiling = VK_IMAGE_TILING_OPTIMAL,
            .usage = VK_IMAGE_USAGE_VIDEO_ENCODE_SRC_BIT_KHR | VK_IMAGE_USAGE_STORAGE_BIT,
            .sharingMode = (nq > 1) ? VK_SHARING_MODE_CONCURRENT : VK_SHARING_MODE_EXCLUSIVE,
            .queueFamilyIndexCount = (nq > 1) ? 2u : 0u,
            .pQueueFamilyIndices = (nq > 1) ? qf_pair : NULL,
            .initialLayout = VK_IMAGE_LAYOUT_UNDEFINED,
        };
        if (s->create_image(s->dev, &src_ci, NULL, &sl->src_img) != VK_SUCCESS) {
            snprintf(error, 256, "vkCreateImage(raw src) failed");
            goto fail;
        }
        VkMemoryRequirements sreq = {0};
        s->get_img_req(s->dev, sl->src_img, &sreq);
        int smt = find_mem(&s->mem_props, sreq.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
        VkMemoryAllocateInfo smai = {.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, .allocationSize = sreq.size, .memoryTypeIndex = (uint32_t)smt};
        if (smt < 0 || s->alloc_mem(s->dev, &smai, NULL, &sl->src_mem) != VK_SUCCESS ||
            s->bind_img_mem(s->dev, sl->src_img, sl->src_mem, 0) != VK_SUCCESS) {
            snprintf(error, 256, "alloc/bind raw src failed");
            goto fail;
        }
        VkImageViewCreateInfo sv_full = {
            .sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO, .image = sl->src_img, .viewType = VK_IMAGE_VIEW_TYPE_2D,
            .format = s->pic_fmt, .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
        };
        VkImageViewCreateInfo sv_y = {
            .sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO, .image = sl->src_img, .viewType = VK_IMAGE_VIEW_TYPE_2D,
            .format = s->y_fmt, .subresourceRange = {VK_IMAGE_ASPECT_PLANE_0_BIT, 0, 1, 0, 1},
        };
        VkImageViewCreateInfo sv_uv = {
            .sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO, .image = sl->src_img, .viewType = VK_IMAGE_VIEW_TYPE_2D,
            .format = s->uv_fmt, .subresourceRange = {VK_IMAGE_ASPECT_PLANE_1_BIT, 0, 1, 0, 1},
        };
        if (s->create_view(s->dev, &sv_full, NULL, &sl->src_view_full) != VK_SUCCESS ||
            s->create_view(s->dev, &sv_y, NULL, &sl->src_view_y) != VK_SUCCESS ||
            s->create_view(s->dev, &sv_uv, NULL, &sl->src_view_uv) != VK_SUCCESS) {
            snprintf(error, 256, "vkCreateImageView(raw src) failed");
            goto fail;
        }
        sl->src_layout = VK_IMAGE_LAYOUT_UNDEFINED;

        VkBufferCreateInfo bci = {
            .sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
            .pNext = &s->profile_list,
            .size = s->bs_alloc_size,
            .usage = VK_BUFFER_USAGE_VIDEO_ENCODE_DST_BIT_KHR,
            .sharingMode = VK_SHARING_MODE_EXCLUSIVE,
        };
        if (s->create_buf(s->dev, &bci, NULL, &sl->bs_buf) != VK_SUCCESS) {
            snprintf(error, 256, "vkCreateBuffer(bitstream) failed");
            goto fail;
        }
        VkMemoryRequirements breq = {0};
        s->get_buf_req(s->dev, sl->bs_buf, &breq);
        int bmt = find_mem(&s->mem_props, breq.memoryTypeBits,
                           VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT |
                           VK_MEMORY_PROPERTY_HOST_CACHED_BIT);
        if (bmt < 0) {
            bmt = find_mem(&s->mem_props, breq.memoryTypeBits,
                           VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
        }
        VkMemoryAllocateInfo bmai = {.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, .allocationSize = breq.size, .memoryTypeIndex = (uint32_t)bmt};
        if (bmt < 0 || s->alloc_mem(s->dev, &bmai, NULL, &sl->bs_mem) != VK_SUCCESS ||
            s->bind_buf_mem(s->dev, sl->bs_buf, sl->bs_mem, 0) != VK_SUCCESS ||
            s->map_mem(s->dev, sl->bs_mem, 0, s->bs_alloc_size, 0, (void **)&sl->bs_mapped) != VK_SUCCESS) {
            snprintf(error, 256, "alloc/map bitstream buffer failed");
            goto fail;
        }

        VkDescriptorSetLayout dsls[VKRAW_DMABUF_CACHE];
        for (int c = 0; c < VKRAW_DMABUF_CACHE; c++) dsls[c] = s->dsl;
        VkDescriptorSetAllocateInfo ds_ai = {.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO, .descriptorPool = s->dp, .descriptorSetCount = VKRAW_DMABUF_CACHE, .pSetLayouts = dsls};
        if (s->alloc_ds(s->dev, &ds_ai, sl->ds) != VK_SUCCESS) goto fail;
        VkDescriptorImageInfo yi = {.imageView = sl->src_view_y, .imageLayout = VK_IMAGE_LAYOUT_GENERAL};
        VkDescriptorImageInfo uvi = {.imageView = sl->src_view_uv, .imageLayout = VK_IMAGE_LAYOUT_GENERAL};
        VkWriteDescriptorSet writes[VKRAW_DMABUF_CACHE * 2];
        for (int c = 0; c < VKRAW_DMABUF_CACHE; c++) {
            writes[c * 2] = (VkWriteDescriptorSet){.sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, .dstSet = sl->ds[c], .dstBinding = 1, .descriptorCount = 1, .descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, .pImageInfo = &yi};
            writes[c * 2 + 1] = (VkWriteDescriptorSet){.sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, .dstSet = sl->ds[c], .dstBinding = 2, .descriptorCount = 1, .descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, .pImageInfo = &uvi};
        }
        s->update_ds(s->dev, VKRAW_DMABUF_CACHE * 2, writes, 0, NULL);

        VkCommandBufferAllocateInfo cba0 = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO, .commandPool = s->comp_cp, .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY, .commandBufferCount = 1};
        VkCommandBufferAllocateInfo cba1 = {.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO, .commandPool = s->enc_cp, .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY, .commandBufferCount = 1};
        if (s->alloc_cb(s->dev, &cba0, &sl->comp_cb) != VK_SUCCESS ||
            s->alloc_cb(s->dev, &cba1, &sl->enc_cb) != VK_SUCCESS) goto fail;

        VkSemaphoreCreateInfo sem_ci = {.sType = VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO};
        VkFenceCreateInfo f_ci = {.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};
        if (s->create_sem(s->dev, &sem_ci, NULL, &sl->acquire_sem) != VK_SUCCESS ||
            s->create_sem(s->dev, &sem_ci, NULL, &sl->comp_done_sem) != VK_SUCCESS ||
            s->create_fence(s->dev, &f_ci, NULL, &sl->comp_fence) != VK_SUCCESS ||
            s->create_fence(s->dev, &f_ci, NULL, &sl->enc_fence) != VK_SUCCESS) goto fail;

        VkQueryPoolVideoEncodeFeedbackCreateInfoKHR qpf = {
            .sType = VK_STRUCTURE_TYPE_QUERY_POOL_VIDEO_ENCODE_FEEDBACK_CREATE_INFO_KHR,
            .pNext = &s->profile,
            .encodeFeedbackFlags = VK_VIDEO_ENCODE_FEEDBACK_BITSTREAM_BUFFER_OFFSET_BIT_KHR |
                                   VK_VIDEO_ENCODE_FEEDBACK_BITSTREAM_BYTES_WRITTEN_BIT_KHR,
        };
        VkQueryPoolCreateInfo qpi = {
            .sType = VK_STRUCTURE_TYPE_QUERY_POOL_CREATE_INFO,
            .pNext = &qpf,
            .queryType = VK_QUERY_TYPE_VIDEO_ENCODE_FEEDBACK_KHR,
            .queryCount = 1,
        };
        if (s->create_qp(s->dev, &qpi, NULL, &sl->query_pool) != VK_SUCCESS) {
            snprintf(error, 256, "vkCreateQueryPool(VIDEO_ENCODE_FEEDBACK) failed");
            goto fail;
        }
    }

    return s;
fail:
    if (!error[0]) snprintf(error, 256, "raw Vulkan Video init failed");
    pico_vkraw_close(s);
    return NULL;
}

