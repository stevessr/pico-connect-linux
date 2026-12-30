// Included by native_vulkan_video.c.
#ifdef PICO_HAS_VKVIDEO_DIRECT_SPV
static int init_direct_compute(PicoVkVideo *s, int kbps, char *error) {
    DirectVkCompute *dc = &s->dc;
    memset(dc, 0, sizeof(*dc));
    if (!s->vk_dev || !s->vk_dev->data) return -1;
    AVHWDeviceContext *hwdev = (AVHWDeviceContext *)s->vk_dev->data;
    AVVulkanDeviceContext *vkctx = hwdev->hwctx;
    if (!vkctx || !vkctx->get_proc_addr || !vkctx->inst || !vkctx->phys_dev || !vkctx->act_dev) {
        return -1;
    }

    // Prefer dedicated async compute queue family when exposed.
    int qf_idx = -1;
    for (int i = 0; i < vkctx->nb_qf; i++) {
        if ((vkctx->qf[i].flags & VK_QUEUE_COMPUTE_BIT) &&
            !(vkctx->qf[i].flags & VK_QUEUE_GRAPHICS_BIT) &&
            vkctx->qf[i].num > 0) {
            qf_idx = vkctx->qf[i].idx;
            break;
        }
    }
    if (qf_idx < 0) {
        for (int i = 0; i < vkctx->nb_qf; i++) {
            if ((vkctx->qf[i].flags & VK_QUEUE_COMPUTE_BIT) && vkctx->qf[i].num > 0) {
                qf_idx = vkctx->qf[i].idx;
                break;
            }
        }
    }
    if (qf_idx < 0) {
        snprintf(error, 256, "no Vulkan compute queue family in AVVulkanDeviceContext");
        return -1;
    }

    dc->inst = vkctx->inst;
    dc->phys = vkctx->phys_dev;
    dc->dev = vkctx->act_dev;
    dc->queue_family = (uint32_t)qf_idx;

    PFN_vkGetInstanceProcAddr gipa = vkctx->get_proc_addr;
    dc->get_dev_proc = (PFN_vkGetDeviceProcAddr)gipa(dc->inst, "vkGetDeviceProcAddr");
    dc->get_mem_props = (PFN_vkGetPhysicalDeviceMemoryProperties)gipa(dc->inst, "vkGetPhysicalDeviceMemoryProperties");
    if (!dc->get_dev_proc || !dc->get_mem_props) return -1;
    dc->get_mem_props(dc->phys, &dc->mem_props);

#define DLOAD(field, sym) do { \
    dc->field = (typeof(dc->field))dc->get_dev_proc(dc->dev, sym); \
    if (!dc->field) { snprintf(error, 256, "missing Vulkan fn %s", sym); goto fail; } \
} while (0)
    DLOAD(get_queue, "vkGetDeviceQueue");
    DLOAD(create_image, "vkCreateImage");
    DLOAD(destroy_image, "vkDestroyImage");
    DLOAD(get_img_req, "vkGetImageMemoryRequirements");
    DLOAD(get_fd_props, "vkGetMemoryFdPropertiesKHR");
    DLOAD(alloc_mem, "vkAllocateMemory");
    DLOAD(free_mem, "vkFreeMemory");
    DLOAD(bind_img_mem, "vkBindImageMemory");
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
    DLOAD(create_pipelines, "vkCreateComputePipelines");
    DLOAD(destroy_pipeline, "vkDestroyPipeline");
    DLOAD(create_cp, "vkCreateCommandPool");
    DLOAD(destroy_cp, "vkDestroyCommandPool");
    DLOAD(alloc_cb, "vkAllocateCommandBuffers");
    DLOAD(reset_cb, "vkResetCommandBuffer");
    DLOAD(begin_cb, "vkBeginCommandBuffer");
    DLOAD(end_cb, "vkEndCommandBuffer");
    DLOAD(cmd_barrier, "vkCmdPipelineBarrier");
    DLOAD(cmd_bind_pipe, "vkCmdBindPipeline");
    DLOAD(cmd_bind_ds, "vkCmdBindDescriptorSets");
    DLOAD(cmd_push, "vkCmdPushConstants");
    DLOAD(cmd_dispatch, "vkCmdDispatch");
    DLOAD(create_fence, "vkCreateFence");
    DLOAD(destroy_fence, "vkDestroyFence");
    DLOAD(reset_fences, "vkResetFences");
    DLOAD(wait_fences, "vkWaitForFences");
    DLOAD(create_sem, "vkCreateSemaphore");
    DLOAD(destroy_sem, "vkDestroySemaphore");
    DLOAD(queue_submit, "vkQueueSubmit");
    DLOAD(dev_wait_idle, "vkDeviceWaitIdle");
    dc->cmd_barrier2 = (PFN_vkCmdPipelineBarrier2)dc->get_dev_proc(dc->dev, "vkCmdPipelineBarrier2");
    dc->queue_submit2 = (PFN_vkQueueSubmit2)dc->get_dev_proc(dc->dev, "vkQueueSubmit2");
    dc->cmd_dispatch_base = (PFN_vkCmdDispatchBase)dc->get_dev_proc(dc->dev, "vkCmdDispatchBase");
    dc->import_sem_fd = (PFN_vkImportSemaphoreFdKHR)dc->get_dev_proc(dc->dev, "vkImportSemaphoreFdKHR");
#undef DLOAD

    dc->get_queue(dc->dev, dc->queue_family, 0, &dc->queue);

    unsigned coded_w = s->dst_w + s->pad;
    unsigned out_w = coded_w;
    unsigned out_h = s->dst_h;
    dc->coded_w = coded_w;
    dc->out_w = out_w;
    dc->out_h = out_h;

    s->enc_frames = av_hwframe_ctx_alloc(s->vk_dev);
    if (!s->enc_frames) goto fail;
    AVHWFramesContext *fctx = (AVHWFramesContext *)s->enc_frames->data;
    AVVulkanFramesContext *vkfctx = fctx->hwctx;
    fctx->format = AV_PIX_FMT_VULKAN;
    fctx->sw_format = s->p010 ? AV_PIX_FMT_P010 : AV_PIX_FMT_NV12;
    fctx->width = (int)out_w;
    fctx->height = (int)out_h;
    fctx->initial_pool_size = 0;
    vkfctx->tiling = VK_IMAGE_TILING_OPTIMAL;
    vkfctx->usage = (VkImageUsageFlagBits)(
        VK_IMAGE_USAGE_VIDEO_ENCODE_SRC_BIT_KHR |
        VK_IMAGE_USAGE_STORAGE_BIT |
        VK_IMAGE_USAGE_SAMPLED_BIT |
        VK_IMAGE_USAGE_TRANSFER_DST_BIT);
    vkfctx->img_flags = VK_IMAGE_CREATE_MUTABLE_FORMAT_BIT | VK_IMAGE_CREATE_EXTENDED_USAGE_BIT;
    int rc = av_hwframe_ctx_init(s->enc_frames);
    if (rc < 0) {
        snprintf(error, 256, "av_hwframe_ctx_init(direct vk enc): %s", av_err2str(rc));
        goto fail;
    }

    if (open_codec(s, s->enc_frames, (int)out_w, (int)out_h, kbps, error) < 0) {
        goto fail;
    }

    VkSamplerCreateInfo sci = {
        .sType = VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO,
        .magFilter = VK_FILTER_LINEAR,
        .minFilter = VK_FILTER_LINEAR,
        .mipmapMode = VK_SAMPLER_MIPMAP_MODE_NEAREST,
        .addressModeU = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
        .addressModeV = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
        .addressModeW = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
        .maxLod = 1.0f,
    };
    if (dc->create_sampler(dc->dev, &sci, NULL, &dc->sampler) != VK_SUCCESS) goto fail;

    VkDescriptorSetLayoutBinding bindings[3] = {
        {.binding = 0, .descriptorType = VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, .descriptorCount = 1, .stageFlags = VK_SHADER_STAGE_COMPUTE_BIT},
        {.binding = 1, .descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, .descriptorCount = 1, .stageFlags = VK_SHADER_STAGE_COMPUTE_BIT},
        {.binding = 2, .descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, .descriptorCount = 1, .stageFlags = VK_SHADER_STAGE_COMPUTE_BIT},
    };
    VkDescriptorSetLayoutCreateInfo dsl_ci = {
        .sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO,
        .bindingCount = 3,
        .pBindings = bindings,
    };
    if (dc->create_dsl(dc->dev, &dsl_ci, NULL, &dc->dsl) != VK_SUCCESS) goto fail;

    VkPushConstantRange pcr = {
        .stageFlags = VK_SHADER_STAGE_COMPUTE_BIT,
        .offset = 0,
        .size = sizeof(DirectPushParams),
    };
    VkPipelineLayoutCreateInfo pl_ci = {
        .sType = VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO,
        .setLayoutCount = 1,
        .pSetLayouts = &dc->dsl,
        .pushConstantRangeCount = 1,
        .pPushConstantRanges = &pcr,
    };
    if (dc->create_pl(dc->dev, &pl_ci, NULL, &dc->pl) != VK_SUCCESS) goto fail;

    const uint32_t *code = s->p010 ? kBgToP010ImgSpv : kBgToNv12ImgSpv;
    size_t code_sz = s->p010 ? sizeof(kBgToP010ImgSpv) : sizeof(kBgToNv12ImgSpv);
    VkShaderModuleCreateInfo sm_ci = {
        .sType = VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
        .codeSize = code_sz,
        .pCode = code,
    };
    if (dc->create_shader(dc->dev, &sm_ci, NULL, &dc->shader) != VK_SUCCESS) goto fail;

    VkComputePipelineCreateInfo cp_ci = {
        .sType = VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO,
        .stage = {
            .sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
            .stage = VK_SHADER_STAGE_COMPUTE_BIT,
            .module = dc->shader,
            .pName = "main",
        },
        .layout = dc->pl,
    };
    if (dc->create_pipelines(dc->dev, VK_NULL_HANDLE, 1, &cp_ci, NULL, &dc->pipeline) != VK_SUCCESS) goto fail;

    VkDescriptorPoolSize psizes[2] = {
        {.type = VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, .descriptorCount = VK_DIRECT_DST_CACHE * VK_DIRECT_DMABUF_CACHE},
        {.type = VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, .descriptorCount = VK_DIRECT_DST_CACHE * VK_DIRECT_DMABUF_CACHE * 2},
    };
    VkDescriptorPoolCreateInfo dp_ci = {
        .sType = VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO,
        .maxSets = VK_DIRECT_DST_CACHE * VK_DIRECT_DMABUF_CACHE,
        .poolSizeCount = 2,
        .pPoolSizes = psizes,
    };
    if (dc->create_dp(dc->dev, &dp_ci, NULL, &dc->dp) != VK_SUCCESS) goto fail;

    VkCommandPoolCreateInfo cpl_ci = {
        .sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
        .flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT,
        .queueFamilyIndex = dc->queue_family,
    };
    if (dc->create_cp(dc->dev, &cpl_ci, NULL, &dc->cp) != VK_SUCCESS) goto fail;

    VkCommandBufferAllocateInfo cb_ai = {
        .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
        .commandPool = dc->cp,
        .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY,
        .commandBufferCount = VK_DIRECT_RING,
    };
    if (dc->alloc_cb(dc->dev, &cb_ai, dc->cbs) != VK_SUCCESS) goto fail;

    VkFenceCreateInfo f_ci = {.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};
    VkSemaphoreCreateInfo s_ci = {.sType = VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO};
    for (int i = 0; i < VK_DIRECT_RING; i++) {
        if (dc->create_fence(dc->dev, &f_ci, NULL, &dc->fences[i]) != VK_SUCCESS) goto fail;
        if (dc->import_sem_fd) {
            if (dc->create_sem(dc->dev, &s_ci, NULL, &dc->acquire_sems[i]) != VK_SUCCESS) {
                dc->acquire_sems[i] = VK_NULL_HANDLE;
            }
        }
    }

    dc->ready = 1;
    s->use_direct = 1;
    return 0;
fail:
    avcodec_free_context(&s->codec);
    av_buffer_unref(&s->enc_frames);
    destroy_direct_compute(dc);
    dc->failed = 1;
    return -1;
}

static DmabufCacheEntry *get_or_import_dmabuf(DirectVkCompute *dc, unsigned num_planes,
                                              const int fds[4], const unsigned strides[4],
                                              const unsigned offsets[4], unsigned src_w, unsigned src_h,
                                              uint32_t drm_fourcc, uint64_t modifier,
                                              uint32_t *swap_rb, char *error) {
    VkFormat fmt = drm_to_vk_format(drm_fourcc, swap_rb);
    if (fmt == VK_FORMAT_UNDEFINED || num_planes == 0 || num_planes > 4) {
        snprintf(error, 256, "unsupported DMA-BUF format/planes for direct Vulkan compute");
        return NULL;
    }
    struct stat st0 = {0};
    if (fds[0] < 0 || fstat(fds[0], &st0) != 0) {
        snprintf(error, 256, "fstat failed on DMA-BUF fd");
        return NULL;
    }
    for (int i = 0; i < VK_DIRECT_DMABUF_CACHE; i++) {
        DmabufCacheEntry *e = &dc->src_cache[i];
        if (e->image && e->dev == (uint64_t)st0.st_dev && e->ino == (uint64_t)st0.st_ino &&
            e->w == src_w && e->h == src_h && e->fourcc == drm_fourcc &&
            e->modifier == modifier && e->num_planes == num_planes) {
            return e;
        }
    }

    // Evict LRU slot (wait only its last ring slot fence when still in flight).
    uint32_t evict_idx = dc->src_lru++ % VK_DIRECT_DMABUF_CACHE;
    DmabufCacheEntry *e = &dc->src_cache[evict_idx];
    if (e->has_ring_slot && e->last_ring_slot < VK_DIRECT_RING && dc->fence_submitted[e->last_ring_slot]) {
        dc->wait_fences(dc->dev, 1, &dc->fences[e->last_ring_slot], VK_TRUE, UINT64_MAX);
        dc->fence_submitted[e->last_ring_slot] = 0;
    }
    if (e->view) {
        for (uint32_t i = 0; i < dc->dst_count; i++) {
            if (dc->dst_cache[i].ds_src_view[evict_idx] == e->view) {
                dc->dst_cache[i].ds_src_view[evict_idx] = VK_NULL_HANDLE;
            }
        }
        dc->destroy_view(dc->dev, e->view, NULL);
    }
    if (e->image) dc->destroy_image(dc->dev, e->image, NULL);
    if (e->mem) dc->free_mem(dc->dev, e->mem, NULL);
    memset(e, 0, sizeof(*e));

    VkSubresourceLayout layouts[4] = {0};
    for (unsigned p = 0; p < num_planes; p++) {
        if (fds[p] < 0) {
            snprintf(error, 256, "invalid plane fd %u", p);
            return NULL;
        }
        if (p > 0) {
            struct stat stp = {0};
            if (fstat(fds[p], &stp) != 0 || stp.st_dev != st0.st_dev || stp.st_ino != st0.st_ino) {
                snprintf(error, 256, "disjoint multi-object DMA-BUF unsupported in direct compute");
                return NULL;
            }
        }
        layouts[p].offset = offsets[p];
        layouts[p].rowPitch = strides[p];
    }

    int dup_fd = fcntl(fds[0], F_DUPFD_CLOEXEC, 0);
    if (dup_fd < 0) {
        snprintf(error, 256, "fcntl(F_DUPFD_CLOEXEC) failed");
        return NULL;
    }

    VkImageDrmFormatModifierExplicitCreateInfoEXT mod_ci = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_EXPLICIT_CREATE_INFO_EXT,
        .drmFormatModifier = modifier,
        .drmFormatModifierPlaneCount = num_planes,
        .pPlaneLayouts = layouts,
    };
    VkExternalMemoryImageCreateInfo ext_ci = {
        .sType = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO,
        .pNext = &mod_ci,
        .handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
    };
    VkImageCreateInfo ici = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
        .pNext = &ext_ci,
        .imageType = VK_IMAGE_TYPE_2D,
        .format = fmt,
        .extent = {src_w, src_h, 1},
        .mipLevels = 1,
        .arrayLayers = 1,
        .samples = VK_SAMPLE_COUNT_1_BIT,
        .tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT,
        .usage = VK_IMAGE_USAGE_SAMPLED_BIT,
        .sharingMode = VK_SHARING_MODE_EXCLUSIVE,
        .initialLayout = VK_IMAGE_LAYOUT_UNDEFINED,
    };
    if (dc->create_image(dc->dev, &ici, NULL, &e->image) != VK_SUCCESS) {
        close(dup_fd);
        snprintf(error, 256, "vkCreateImage(DMABUF) failed");
        return NULL;
    }
    VkMemoryRequirements req = {0};
    dc->get_img_req(dc->dev, e->image, &req);
    VkMemoryFdPropertiesKHR fd_props = {.sType = VK_STRUCTURE_TYPE_MEMORY_FD_PROPERTIES_KHR};
    if (dc->get_fd_props(dc->dev, VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT, dup_fd, &fd_props) != VK_SUCCESS) {
        close(dup_fd);
        dc->destroy_image(dc->dev, e->image, NULL);
        e->image = VK_NULL_HANDLE;
        snprintf(error, 256, "vkGetMemoryFdPropertiesKHR failed");
        return NULL;
    }
    uint32_t bits = req.memoryTypeBits & fd_props.memoryTypeBits;
    int mt = find_mem_type(&dc->mem_props, bits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    if (mt < 0) mt = find_mem_type(&dc->mem_props, bits, 0);
    if (mt < 0) {
        close(dup_fd);
        dc->destroy_image(dc->dev, e->image, NULL);
        e->image = VK_NULL_HANDLE;
        snprintf(error, 256, "no compatible memory type for DMA-BUF");
        return NULL;
    }
    VkImportMemoryFdInfoKHR imp = {
        .sType = VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR,
        .handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
        .fd = dup_fd,
    };
    VkMemoryDedicatedAllocateInfo ded = {
        .sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO,
        .pNext = &imp,
        .image = e->image,
    };
    VkMemoryAllocateInfo mai = {
        .sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
        .pNext = &ded,
        .allocationSize = req.size,
        .memoryTypeIndex = (uint32_t)mt,
    };
    if (dc->alloc_mem(dc->dev, &mai, NULL, &e->mem) != VK_SUCCESS) {
        close(dup_fd);
        dc->destroy_image(dc->dev, e->image, NULL);
        e->image = VK_NULL_HANDLE;
        snprintf(error, 256, "vkAllocateMemory(DMABUF) failed");
        return NULL;
    }
    // Vulkan now owns dup_fd.
    if (dc->bind_img_mem(dc->dev, e->image, e->mem, 0) != VK_SUCCESS) {
        dc->free_mem(dc->dev, e->mem, NULL);
        dc->destroy_image(dc->dev, e->image, NULL);
        e->image = VK_NULL_HANDLE;
        e->mem = VK_NULL_HANDLE;
        snprintf(error, 256, "vkBindImageMemory(DMABUF) failed");
        return NULL;
    }
    VkImageViewCreateInfo iv_ci = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO,
        .image = e->image,
        .viewType = VK_IMAGE_VIEW_TYPE_2D,
        .format = fmt,
        .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
    };
    if (dc->create_view(dc->dev, &iv_ci, NULL, &e->view) != VK_SUCCESS) {
        dc->free_mem(dc->dev, e->mem, NULL);
        dc->destroy_image(dc->dev, e->image, NULL);
        e->image = VK_NULL_HANDLE;
        e->mem = VK_NULL_HANDLE;
        snprintf(error, 256, "vkCreateImageView(DMABUF) failed");
        return NULL;
    }
    e->dev = (uint64_t)st0.st_dev;
    e->ino = (uint64_t)st0.st_ino;
    e->w = src_w;
    e->h = src_h;
    e->fourcc = drm_fourcc;
    e->modifier = modifier;
    e->num_planes = num_planes;
    e->layout = VK_IMAGE_LAYOUT_UNDEFINED;
    return e;
}

static DstCacheEntry *get_or_create_dst_entry(DirectVkCompute *dc, const AVVkFrame *vkf, int p010, char *error) {
    for (uint32_t i = 0; i < dc->dst_count; i++) {
        if (dc->dst_cache[i].img0 == vkf->img[0] && dc->dst_cache[i].img1 == vkf->img[1]) {
            return &dc->dst_cache[i];
        }
    }
    if (dc->dst_count >= VK_DIRECT_DST_CACHE) {
        snprintf(error, 256, "direct Vulkan dst view cache full");
        return NULL;
    }
    DstCacheEntry *d = &dc->dst_cache[dc->dst_count];
    memset(d, 0, sizeof(*d));
    int multiplane = (vkf->img[1] == VK_NULL_HANDLE);
    VkImageViewCreateInfo vy = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO,
        .image = vkf->img[0],
        .viewType = VK_IMAGE_VIEW_TYPE_2D,
        .format = p010 ? VK_FORMAT_R16_UNORM : VK_FORMAT_R8_UNORM,
        .subresourceRange = {multiplane ? VK_IMAGE_ASPECT_PLANE_0_BIT : VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
    };
    VkImageViewCreateInfo vuv = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO,
        .image = multiplane ? vkf->img[0] : vkf->img[1],
        .viewType = VK_IMAGE_VIEW_TYPE_2D,
        .format = p010 ? VK_FORMAT_R16G16_UNORM : VK_FORMAT_R8G8_UNORM,
        .subresourceRange = {multiplane ? VK_IMAGE_ASPECT_PLANE_1_BIT : VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
    };
    if (dc->create_view(dc->dev, &vy, NULL, &d->view_y) != VK_SUCCESS ||
        dc->create_view(dc->dev, &vuv, NULL, &d->view_uv) != VK_SUCCESS) {
        if (d->view_y) dc->destroy_view(dc->dev, d->view_y, NULL);
        if (d->view_uv) dc->destroy_view(dc->dev, d->view_uv, NULL);
        snprintf(error, 256, "vkCreateImageView(NV12/P010 dst) failed");
        return NULL;
    }
    VkDescriptorSetLayout layouts[VK_DIRECT_DMABUF_CACHE];
    for (int k = 0; k < VK_DIRECT_DMABUF_CACHE; k++) layouts[k] = dc->dsl;
    VkDescriptorSetAllocateInfo ds_ai = {
        .sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO,
        .descriptorPool = dc->dp,
        .descriptorSetCount = VK_DIRECT_DMABUF_CACHE,
        .pSetLayouts = layouts,
    };
    if (dc->alloc_ds(dc->dev, &ds_ai, d->ds) != VK_SUCCESS) {
        dc->destroy_view(dc->dev, d->view_y, NULL);
        dc->destroy_view(dc->dev, d->view_uv, NULL);
        snprintf(error, 256, "vkAllocateDescriptorSets failed");
        return NULL;
    }
    VkDescriptorImageInfo yi = {.imageView = d->view_y, .imageLayout = VK_IMAGE_LAYOUT_GENERAL};
    VkDescriptorImageInfo uvi = {.imageView = d->view_uv, .imageLayout = VK_IMAGE_LAYOUT_GENERAL};
    VkWriteDescriptorSet writes[VK_DIRECT_DMABUF_CACHE * 2];
    for (int k = 0; k < VK_DIRECT_DMABUF_CACHE; k++) {
        writes[k * 2] = (VkWriteDescriptorSet){.sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, .dstSet = d->ds[k], .dstBinding = 1, .descriptorCount = 1, .descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, .pImageInfo = &yi};
        writes[k * 2 + 1] = (VkWriteDescriptorSet){.sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET, .dstSet = d->ds[k], .dstBinding = 2, .descriptorCount = 1, .descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, .pImageInfo = &uvi};
        d->ds_src_view[k] = VK_NULL_HANDLE;
    }
    dc->update_ds(dc->dev, VK_DIRECT_DMABUF_CACHE * 2, writes, 0, NULL);
    d->img0 = vkf->img[0];
    d->img1 = vkf->img[1];
    d->initialized = 0;
    dc->dst_count++;
    return d;
}

static int encode_direct_dmabuf(PicoVkVideo *s, unsigned num_planes,
                                const int fds[4], const unsigned strides[4],
                                const unsigned offsets[4], unsigned src_w, unsigned src_h,
                                uint32_t drm_fourcc, uint64_t modifier, int idr,
                                const uint8_t **data, int64_t *pts, char *error,
                                const uint32_t damage_groups[4]) {
    DirectVkCompute *dc = &s->dc;
    uint32_t swap_rb = 0;
    DmabufCacheEntry *src = get_or_import_dmabuf(
        dc, num_planes, fds, strides, offsets, src_w, src_h, drm_fourcc, modifier, &swap_rb, error);
    if (!src) return -1;
    uint32_t src_idx = (uint32_t)(src - dc->src_cache);

    av_frame_unref(s->vk_frame);
    CHECK_AV(av_hwframe_get_buffer(s->enc_frames, s->vk_frame, 0));
    AVVkFrame *vkf = (AVVkFrame *)s->vk_frame->data[0];
    AVHWFramesContext *fctx = (AVHWFramesContext *)s->enc_frames->data;
    AVVulkanFramesContext *vkfctx = fctx->hwctx;
    AVHWDeviceContext *hwdev = (AVHWDeviceContext *)s->vk_dev->data;
    int multiplane = (vkf->img[1] == VK_NULL_HANDLE);

    DstCacheEntry *dst = get_or_create_dst_entry(dc, vkf, s->p010, error);
    if (!dst) goto fail;

    uint32_t slot = dc->ring_idx++ % VK_DIRECT_RING;
    if (dc->fence_submitted[slot]) {
        dc->wait_fences(dc->dev, 1, &dc->fences[slot], VK_TRUE, UINT64_MAX);
        dc->fence_submitted[slot] = 0;
    }
    dc->reset_fences(dc->dev, 1, &dc->fences[slot]);

    // Per-(dst, src_cache_idx) descriptor cache eliminates vkUpdateDescriptorSets in steady state.
    if (dst->ds_src_view[src_idx] != src->view) {
        VkDescriptorImageInfo si = {
            .sampler = dc->sampler,
            .imageView = src->view,
            .imageLayout = VK_IMAGE_LAYOUT_GENERAL,
        };
        VkWriteDescriptorSet w0 = {
            .sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,
            .dstSet = dst->ds[src_idx],
            .dstBinding = 0,
            .descriptorCount = 1,
            .descriptorType = VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
            .pImageInfo = &si,
        };
        dc->update_ds(dc->dev, 1, &w0, 0, NULL);
        dst->ds_src_view[src_idx] = src->view;
    }

    // Optional GPU-only DMA-BUF implicit write fence import via sync_file.
    int wait_acq = 0;
    if (dc->acquire_sems[slot] && dc->import_sem_fd) {
        struct pico_dma_buf_export_sync_file ex = {.flags = PICO_DMA_BUF_SYNC_READ, .fd = -1};
        if (ioctl(fds[0], PICO_DMA_BUF_IOCTL_EXPORT_SYNC_FILE, &ex) == 0 && ex.fd >= 0) {
            VkImportSemaphoreFdInfoKHR imp = {
                .sType = VK_STRUCTURE_TYPE_IMPORT_SEMAPHORE_FD_INFO_KHR,
                .semaphore = dc->acquire_sems[slot],
                .flags = VK_SEMAPHORE_IMPORT_TEMPORARY_BIT,
                .handleType = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT,
                .fd = ex.fd,
            };
            if (dc->import_sem_fd(dc->dev, &imp) == VK_SUCCESS) {
                wait_acq = 1;
            } else {
                close(ex.fd);
            }
        }
    }

    VkCommandBuffer cb = dc->cbs[slot];
    dc->reset_cb(cb, 0);
    VkCommandBufferBeginInfo bi = {
        .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
        .flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
    };
    if (dc->begin_cb(cb, &bi) != VK_SUCCESS) {
        snprintf(error, 256, "vkBeginCommandBuffer failed");
        goto fail;
    }

    if (vkfctx->lock_frame) vkfctx->lock_frame(fctx, vkf);
    uint64_t wait_sem_val[2] = {vkf->sem_value[0], multiplane ? 0 : vkf->sem_value[1]};
    uint64_t sig_sem_val[2] = {vkf->sem_value[0] + 1, multiplane ? 0 : (vkf->sem_value[1] + 1)};

    if (dc->cmd_barrier2) {
        VkImageMemoryBarrier2 b2[3] = {
            {
                .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
                .srcStageMask = VK_PIPELINE_STAGE_2_NONE,
                .srcAccessMask = 0,
                .dstStageMask = VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
                .dstAccessMask = VK_ACCESS_2_SHADER_READ_BIT,
                .oldLayout = src->layout,
                .newLayout = VK_IMAGE_LAYOUT_GENERAL,
                .srcQueueFamilyIndex = VK_QUEUE_FAMILY_FOREIGN_EXT,
                .dstQueueFamilyIndex = dc->queue_family,
                .image = src->image,
                .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
            },
            {
                .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
                .srcStageMask = VK_PIPELINE_STAGE_2_NONE,
                .srcAccessMask = 0,
                .dstStageMask = VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
                .dstAccessMask = VK_ACCESS_2_SHADER_WRITE_BIT,
                .oldLayout = vkf->layout[0],
                .newLayout = VK_IMAGE_LAYOUT_GENERAL,
                .srcQueueFamilyIndex = vkf->queue_family[0],
                .dstQueueFamilyIndex = dc->queue_family,
                .image = vkf->img[0],
                .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
            },
        };
        uint32_t nb = 2;
        if (!multiplane) {
            b2[nb++] = (VkImageMemoryBarrier2){
                .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
                .srcStageMask = VK_PIPELINE_STAGE_2_NONE,
                .srcAccessMask = 0,
                .dstStageMask = VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
                .dstAccessMask = VK_ACCESS_2_SHADER_WRITE_BIT,
                .oldLayout = vkf->layout[1],
                .newLayout = VK_IMAGE_LAYOUT_GENERAL,
                .srcQueueFamilyIndex = vkf->queue_family[1],
                .dstQueueFamilyIndex = dc->queue_family,
                .image = vkf->img[1],
                .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
            };
        }
        VkDependencyInfo dep = {
            .sType = VK_STRUCTURE_TYPE_DEPENDENCY_INFO,
            .imageMemoryBarrierCount = nb,
            .pImageMemoryBarriers = b2,
        };
        dc->cmd_barrier2(cb, &dep);
    } else {
        VkImageMemoryBarrier barriers[3] = {
            {
                .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                .srcAccessMask = 0,
                .dstAccessMask = VK_ACCESS_SHADER_READ_BIT,
                .oldLayout = src->layout,
                .newLayout = VK_IMAGE_LAYOUT_GENERAL,
                .srcQueueFamilyIndex = VK_QUEUE_FAMILY_FOREIGN_EXT,
                .dstQueueFamilyIndex = dc->queue_family,
                .image = src->image,
                .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
            },
            {
                .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                .srcAccessMask = 0,
                .dstAccessMask = VK_ACCESS_SHADER_WRITE_BIT,
                .oldLayout = vkf->layout[0],
                .newLayout = VK_IMAGE_LAYOUT_GENERAL,
                .srcQueueFamilyIndex = vkf->queue_family[0],
                .dstQueueFamilyIndex = dc->queue_family,
                .image = vkf->img[0],
                .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
            },
        };
        uint32_t nb = 2;
        if (!multiplane) {
            barriers[nb++] = (VkImageMemoryBarrier){
                .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                .srcAccessMask = 0,
                .dstAccessMask = VK_ACCESS_SHADER_WRITE_BIT,
                .oldLayout = vkf->layout[1],
                .newLayout = VK_IMAGE_LAYOUT_GENERAL,
                .srcQueueFamilyIndex = vkf->queue_family[1],
                .dstQueueFamilyIndex = dc->queue_family,
                .image = vkf->img[1],
                .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
            };
        }
        dc->cmd_barrier(cb, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                        0, 0, NULL, 0, NULL, nb, barriers);
    }

    dc->cmd_bind_pipe(cb, VK_PIPELINE_BIND_POINT_COMPUTE, dc->pipeline);
    dc->cmd_bind_ds(cb, VK_PIPELINE_BIND_POINT_COMPUTE, dc->pl, 0, 1, &dst->ds[src_idx], 0, NULL);
    DirectPushParams push = {
        .dst_w = s->dst_w,
        .dst_h = s->dst_h,
        .padded_w = dc->out_w,
        .padded_h = dc->out_h,
        .rotation = s->rotation,
        .swap_rb = swap_rb,
        .limited = 1u,
        .src_w = src->w,
        .src_h = src->h,
    };
    dc->cmd_push(cb, dc->pl, VK_SHADER_STAGE_COMPUTE_BIT, 0, sizeof(push), &push);
    uint32_t gx = (dc->out_w + 63u) / 64u;
    uint32_t gy = (dc->out_h + 7u) / 8u;
    int use_partial = damage_groups && dc->cmd_dispatch_base && dst->initialized
        && s->rotation == 0 && src_w == s->dst_w && src_h == s->dst_h
        && damage_groups[2] > 0 && damage_groups[3] > 0
        && damage_groups[0] <= gx && damage_groups[2] <= gx - damage_groups[0]
        && damage_groups[1] <= gy && damage_groups[3] <= gy - damage_groups[1];
    if (use_partial) {
        dc->cmd_dispatch_base(cb, damage_groups[0], damage_groups[1], 0,
                              damage_groups[2], damage_groups[3], 1);
    } else {
        dc->cmd_dispatch(cb, gx, gy, 1);
        dst->initialized = 1;
    }

    if (dc->cmd_barrier2) {
        VkImageMemoryBarrier2 rel2 = {
            .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER_2,
            .srcStageMask = VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
            .srcAccessMask = VK_ACCESS_2_SHADER_READ_BIT,
            .dstStageMask = VK_PIPELINE_STAGE_2_NONE,
            .dstAccessMask = 0,
            .oldLayout = VK_IMAGE_LAYOUT_GENERAL,
            .newLayout = VK_IMAGE_LAYOUT_GENERAL,
            .srcQueueFamilyIndex = dc->queue_family,
            .dstQueueFamilyIndex = VK_QUEUE_FAMILY_FOREIGN_EXT,
            .image = src->image,
            .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
        };
        VkDependencyInfo dep = {
            .sType = VK_STRUCTURE_TYPE_DEPENDENCY_INFO,
            .imageMemoryBarrierCount = 1,
            .pImageMemoryBarriers = &rel2,
        };
        dc->cmd_barrier2(cb, &dep);
    } else {
        VkImageMemoryBarrier rel = {
            .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
            .srcAccessMask = VK_ACCESS_SHADER_READ_BIT,
            .dstAccessMask = 0,
            .oldLayout = VK_IMAGE_LAYOUT_GENERAL,
            .newLayout = VK_IMAGE_LAYOUT_GENERAL,
            .srcQueueFamilyIndex = dc->queue_family,
            .dstQueueFamilyIndex = VK_QUEUE_FAMILY_FOREIGN_EXT,
            .image = src->image,
            .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
        };
        dc->cmd_barrier(cb, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT,
                        0, 0, NULL, 0, NULL, 1, &rel);
    }
    src->layout = VK_IMAGE_LAYOUT_GENERAL;

    if (dc->end_cb(cb) != VK_SUCCESS) {
        if (vkfctx->unlock_frame) vkfctx->unlock_frame(fctx, vkf);
        snprintf(error, 256, "vkEndCommandBuffer failed");
        goto fail;
    }

    VkSemaphore wait_sems[3] = {0};
    VkPipelineStageFlags wait_stages[3] = {0};
    uint64_t wait_vals[3] = {0};
    uint32_t nwait = 0;
    if (vkf->sem[0]) {
        wait_sems[nwait] = vkf->sem[0];
        wait_stages[nwait] = VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT;
        wait_vals[nwait] = wait_sem_val[0];
        nwait++;
    }
    if (!multiplane && vkf->sem[1]) {
        wait_sems[nwait] = vkf->sem[1];
        wait_stages[nwait] = VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT;
        wait_vals[nwait] = wait_sem_val[1];
        nwait++;
    }
    if (wait_acq) {
        wait_sems[nwait] = dc->acquire_sems[slot];
        wait_stages[nwait] = VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT;
        wait_vals[nwait] = 0;
        nwait++;
    }

    VkSemaphore sig_sems[2] = {vkf->sem[0], multiplane ? VK_NULL_HANDLE : vkf->sem[1]};
    uint32_t nsig = multiplane ? 1u : 2u;
    VkResult vrc;
    lock_vk_queue(hwdev, dc->queue_family, 0);
    if (dc->queue_submit2) {
        VkSemaphoreSubmitInfo w2[3] = {0};
        for (uint32_t i = 0; i < nwait; i++) {
            w2[i].sType = VK_STRUCTURE_TYPE_SEMAPHORE_SUBMIT_INFO;
            w2[i].semaphore = wait_sems[i];
            w2[i].value = wait_vals[i];
            w2[i].stageMask = VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT;
        }
        VkSemaphoreSubmitInfo s2[2] = {0};
        for (uint32_t i = 0; i < nsig; i++) {
            s2[i].sType = VK_STRUCTURE_TYPE_SEMAPHORE_SUBMIT_INFO;
            s2[i].semaphore = sig_sems[i];
            s2[i].value = sig_sem_val[i];
            s2[i].stageMask = VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT;
        }
        VkCommandBufferSubmitInfo cbi = {
            .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_SUBMIT_INFO,
            .commandBuffer = cb,
        };
        VkSubmitInfo2 sub2 = {
            .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO_2,
            .waitSemaphoreInfoCount = nwait,
            .pWaitSemaphoreInfos = nwait ? w2 : NULL,
            .commandBufferInfoCount = 1,
            .pCommandBufferInfos = &cbi,
            .signalSemaphoreInfoCount = nsig,
            .pSignalSemaphoreInfos = s2,
        };
        vrc = dc->queue_submit2(dc->queue, 1, &sub2, dc->fences[slot]);
    } else {
        VkTimelineSemaphoreSubmitInfo tl_info = {
            .sType = VK_STRUCTURE_TYPE_TIMELINE_SEMAPHORE_SUBMIT_INFO,
            .waitSemaphoreValueCount = nwait,
            .pWaitSemaphoreValues = nwait ? wait_vals : NULL,
            .signalSemaphoreValueCount = nsig,
            .pSignalSemaphoreValues = sig_sem_val,
        };
        VkSubmitInfo sub = {
            .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
            .pNext = &tl_info,
            .waitSemaphoreCount = nwait,
            .pWaitSemaphores = nwait ? wait_sems : NULL,
            .pWaitDstStageMask = nwait ? wait_stages : NULL,
            .commandBufferCount = 1,
            .pCommandBuffers = &cb,
            .signalSemaphoreCount = nsig,
            .pSignalSemaphores = sig_sems,
        };
        vrc = dc->queue_submit(dc->queue, 1, &sub, dc->fences[slot]);
    }
    unlock_vk_queue(hwdev, dc->queue_family, 0);
    if (vrc != VK_SUCCESS) {
        if (vkfctx->unlock_frame) vkfctx->unlock_frame(fctx, vkf);
        snprintf(error, 256, "vkQueueSubmit(direct compute) failed: %d", (int)vrc);
        goto fail;
    }
    dc->fence_submitted[slot] = 1;
    dc->last_slot = slot;
    src->has_ring_slot = 1;
    src->last_ring_slot = slot;
    vkf->sem_value[0] = sig_sem_val[0];
    vkf->layout[0] = VK_IMAGE_LAYOUT_GENERAL;
    vkf->access[0] = VK_ACCESS_2_SHADER_WRITE_BIT;
    vkf->queue_family[0] = dc->queue_family;
    if (!multiplane) {
        vkf->sem_value[1] = sig_sem_val[1];
        vkf->layout[1] = VK_IMAGE_LAYOUT_GENERAL;
        vkf->access[1] = VK_ACCESS_2_SHADER_WRITE_BIT;
        vkf->queue_family[1] = dc->queue_family;
    }
    if (vkfctx->unlock_frame) vkfctx->unlock_frame(fctx, vkf);

    s->vk_frame->pts = s->pts++;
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
    av_frame_unref(s->vk_frame);
    return -1;
}
#endif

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
    s->cached = av_frame_alloc();
    REQUIRE(s->packet && s->drm_frame && s->vk_in_frame && s->vk_frame && s->cached);

    const char *dev = (drm_node && drm_node[0]) ? drm_node : NULL;
    // Derive Vulkan device from the requested DRM render node so we land on the exact GPU.
    if (dev) {
        int rc = av_hwdevice_ctx_create(&s->drm_dev, AV_HWDEVICE_TYPE_DRM, dev, NULL, 0);
        if (rc >= 0) {
            rc = av_hwdevice_ctx_create_derived(&s->vk_dev, AV_HWDEVICE_TYPE_VULKAN, s->drm_dev, 0);
        }
        if (rc < 0) {
            av_buffer_unref(&s->drm_dev);
            CHECK_AV(av_hwdevice_ctx_create(&s->vk_dev, AV_HWDEVICE_TYPE_VULKAN, dev, NULL, 0));
        }
    } else {
        CHECK_AV(av_hwdevice_ctx_create(&s->vk_dev, AV_HWDEVICE_TYPE_VULKAN, NULL, NULL, 0));
    }

#ifdef PICO_HAS_VKVIDEO_DIRECT_SPV
#ifndef PICO_DEFAULT_VKVIDEO_DIRECT_COMPUTE
#define PICO_DEFAULT_VKVIDEO_DIRECT_COMPUTE 1
#endif
    const char *dc_env = getenv("PICO_VKVIDEO_DIRECT_COMPUTE");
    int want_dc = dc_env ? (strcmp(dc_env, "0") != 0) : PICO_DEFAULT_VKVIDEO_DIRECT_COMPUTE;
    if (want_dc) {
        char dc_err[256] = {0};
        if (init_direct_compute(s, kbps, dc_err) != 0) {
            // Fall back cleanly to libplacebo filtergraph on unsupported drivers.
            fprintf(stderr, "pico_vkvideo: direct compute unavailable (%s); falling back to FFmpeg filtergraph\n", dc_err);
            error[0] = '\0';
        }
    }
#else
    (void)kbps;
#endif
    return s;
fail:
    pico_vkvideo_close(s);
    return NULL;
}

