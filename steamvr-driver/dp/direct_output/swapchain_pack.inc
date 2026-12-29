// Out-of-line LinuxDpDirectOutput swapchain, KMS buffer, descriptor, shader, and pipeline methods.
// Included inside namespace pico_dp at the bottom of direct_output_impl.inc.

inline VkImageView LinuxDpDirectOutput::GetOrCreateEyeView(VkImage img, VkFormat fmt) {
    auto it = eye_views_.find(img);
    if (it != eye_views_.end()) return it->second;
    if (!pfn_create_img_view_) return VK_NULL_HANDLE;
    VkImageViewCreateInfo ivci{};
    ivci.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO;
    ivci.image = img;
    ivci.viewType = VK_IMAGE_VIEW_TYPE_2D;
    ivci.format = fmt;
    ivci.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
    VkImageView view = VK_NULL_HANDLE;
    if (pfn_create_img_view_(device_, &ivci, nullptr, &view) != VK_SUCCESS) {
        return VK_NULL_HANDLE;
    }
    eye_views_[img] = view;
    return view;
}

inline bool LinuxDpDirectOutput::InitOutput() {
    VkDisplayKHR display = VK_NULL_HANDLE;
    if (!AcquireTargetDisplay(display) || display == VK_NULL_HANDLE) return false;

    // Pick exact 5176x2804@90Hz mode (or create it if EDID omitted it)
    uint32_t mcnt = 0;
    VkDisplayModeKHR chosen_mode = VK_NULL_HANDLE;
    uint32_t best_w = 0, best_h = 0;
    uint32_t best_rate_mhz = 0;
    uint32_t best_rate_diff = UINT32_MAX;
    if (pfn_get_disp_modes_(phys_, display, &mcnt, nullptr) == VK_SUCCESS && mcnt > 0) {
        std::vector<VkDisplayModePropertiesKHR> modes(mcnt);
        pfn_get_disp_modes_(phys_, display, &mcnt, modes.data());
        DpLog("[pico_dp] InitOutput: %u display mode(s) enumerated:\n", mcnt);
        for (const auto& m : modes) {
            const auto& r = m.parameters.visibleRegion;
            DpLog("[pico_dp]   mode: %ux%u @ %u mHz\n",
                  r.width, r.height, m.parameters.refreshRate);
            if (r.width == DpTargetWidth() && r.height == DpTargetHeight()) {
                uint32_t diff = (m.parameters.refreshRate > DpTargetRefreshMhz())
                                    ? (m.parameters.refreshRate - DpTargetRefreshMhz())
                                    : (DpTargetRefreshMhz() - m.parameters.refreshRate);
                if (diff < best_rate_diff) {
                    best_rate_diff = diff;
                    best_rate_mhz = m.parameters.refreshRate;
                    chosen_mode = m.displayMode;
                    best_w = r.width;
                    best_h = r.height;
                }
            }
        }
        if (chosen_mode == VK_NULL_HANDLE && std::getenv("PICO_DP_ALLOW_ANY_MODE")) {
            chosen_mode = modes[0].displayMode;
            best_w = modes[0].parameters.visibleRegion.width;
            best_h = modes[0].parameters.visibleRegion.height;
            best_rate_mhz = modes[0].parameters.refreshRate;
        }
    }
    if (DpTestModeOverride().mhz != 0 && best_rate_diff > 500) {
        DpLog("[pico_dp] InitOutput: test refresh %u mHz not in EDID, creating custom mode\n",
              DpTargetRefreshMhz());
        chosen_mode = VK_NULL_HANDLE;
    }
    if (chosen_mode == VK_NULL_HANDLE && pfn_create_disp_mode_) {
        VkDisplayModeCreateInfoKHR dmci{};
        dmci.sType = VK_STRUCTURE_TYPE_DISPLAY_MODE_CREATE_INFO_KHR;
        dmci.parameters.visibleRegion = {DpTargetWidth(), DpTargetHeight()};
        dmci.parameters.refreshRate = DpTargetRefreshMhz();
        const VkResult cr = pfn_create_disp_mode_(phys_, display, &dmci, nullptr, &chosen_mode);
        DpLog("[pico_dp] InitOutput: vkCreateDisplayModeKHR(%ux%u @ %u mHz) -> %d\n",
              DpTargetWidth(), DpTargetHeight(), DpTargetRefreshMhz(), static_cast<int>(cr));
        if (cr == VK_SUCCESS) {
            best_w = DpTargetWidth();
            best_h = DpTargetHeight();
            best_rate_mhz = DpTargetRefreshMhz();
        }
    }
    if (chosen_mode == VK_NULL_HANDLE || best_w < 920 || best_h < 8) {
        DpLog("[pico_dp] InitOutput: no valid 5176x2804 display mode found (mcnt=%u)\n", mcnt);
        return false;
    }
    DpLog("[pico_dp] InitOutput: selected display mode %ux%u @ %u mHz (rate_diff=%u mHz)\n",
          best_w, best_h, best_rate_mhz, best_rate_diff);

    // Find a compatible display plane (fail cleanly instead of guessing plane 0)
    uint32_t plane_idx = 0;
    uint32_t plane_stack = 0;
    bool found_plane = false;
    {
        uint32_t pcnt = 0;
        if (pfn_get_disp_planes_(phys_, &pcnt, nullptr) == VK_SUCCESS && pcnt > 0) {
            std::vector<VkDisplayPlanePropertiesKHR> pprops(pcnt);
            if (pfn_get_disp_planes_(phys_, &pcnt, pprops.data()) == VK_SUCCESS) {
                for (uint32_t i = 0; i < pcnt; ++i) {
                    if (pprops[i].currentDisplay != VK_NULL_HANDLE &&
                        pprops[i].currentDisplay != display) {
                        continue;
                    }
                    uint32_t scnt = 0;
                    if (pfn_get_plane_displays_(phys_, i, &scnt, nullptr) != VK_SUCCESS || scnt == 0) {
                        continue;
                    }
                    std::vector<VkDisplayKHR> supp(scnt);
                    if (pfn_get_plane_displays_(phys_, i, &scnt, supp.data()) != VK_SUCCESS) {
                        continue;
                    }
                    if (std::find(supp.begin(), supp.end(), display) != supp.end()) {
                        plane_idx = i;
                        plane_stack = pprops[i].currentStackIndex;
                        found_plane = true;
                        break;
                    }
                }
            }
        }
    }
    if (!found_plane) {
        DpLog("[pico_dp] InitOutput: no compatible display plane found\n");
        return false;
    }

    VkDisplaySurfaceCreateInfoKHR dsci{};
    dsci.sType = VK_STRUCTURE_TYPE_DISPLAY_SURFACE_CREATE_INFO_KHR;
    dsci.displayMode = chosen_mode;
    dsci.planeIndex = plane_idx;
    dsci.planeStackIndex = plane_stack;
    dsci.transform = VK_SURFACE_TRANSFORM_IDENTITY_BIT_KHR;
    dsci.globalAlpha = 1.0f;
    dsci.alphaMode = VK_DISPLAY_PLANE_ALPHA_OPAQUE_BIT_KHR;
    dsci.imageExtent = {best_w, best_h};
    if (pfn_create_display_surf_(instance_, &dsci, nullptr, &surface_) != VK_SUCCESS) {
        return false;
    }

    VkBool32 surf_supported = VK_FALSE;
    if (pfn_get_surf_support_(phys_, queue_family_, surface_, &surf_supported) != VK_SUCCESS ||
        surf_supported != VK_TRUE) {
        return false;
    }

    VkSurfaceCapabilitiesKHR caps{};
    if (pfn_get_surf_caps_(phys_, surface_, &caps) != VK_SUCCESS) return false;

    // Log supported present modes & surface capabilities for DP-1 diagnostics
    if (pfn_get_surf_present_) {
        uint32_t pmcnt = 0;
        if (pfn_get_surf_present_(phys_, surface_, &pmcnt, nullptr) == VK_SUCCESS && pmcnt > 0) {
            std::vector<VkPresentModeKHR> pms(pmcnt);
            if (pfn_get_surf_present_(phys_, surface_, &pmcnt, pms.data()) == VK_SUCCESS) {
                std::string pmlist;
                for (uint32_t i = 0; i < pmcnt; ++i) {
                    if (i > 0) pmlist += ",";
                    pmlist += std::to_string(static_cast<int>(pms[i]));
                }
                DpLog("[pico_dp] InitOutput: caps minImg=%u maxImg=%u curTf=0x%x suppTf=0x%x presentModes=[%s]\n",
                      caps.minImageCount, caps.maxImageCount,
                      static_cast<unsigned>(caps.currentTransform),
                      static_cast<unsigned>(caps.supportedTransforms),
                      pmlist.c_str());
            }
        }
    }

    // Prefer R8G8B8A8_UNORM (official NV_FORMAT 0x20 -> DXGI_FORMAT_R8G8B8A8_UNORM),
    // fallback to B8G8R8A8_UNORM or A2B10G10R10_UNORM_PACK32.
    uint32_t fcnt = 0;
    if (pfn_get_surf_fmts_(phys_, surface_, &fcnt, nullptr) != VK_SUCCESS || fcnt == 0) {
        return false;
    }
    std::vector<VkSurfaceFormatKHR> fmts(fcnt);
    if (pfn_get_surf_fmts_(phys_, surface_, &fcnt, fmts.data()) != VK_SUCCESS) return false;
    {
        std::string fmtlist;
        for (uint32_t i = 0; i < fcnt && i < 12u; ++i) {
            if (i > 0) fmtlist += ",";
            fmtlist += std::to_string(static_cast<int>(fmts[i].format)) + "/" +
                       std::to_string(static_cast<int>(fmts[i].colorSpace));
        }
        DpLog("[pico_dp] InitOutput: surfaceFormats(%u)=[%s]\n", fcnt, fmtlist.c_str());
    }
    VkSurfaceFormatKHR chosen_fmt = fmts[0];
    for (VkFormat pref : {VK_FORMAT_R8G8B8A8_UNORM, VK_FORMAT_A8B8G8R8_UNORM_PACK32,
                          VK_FORMAT_B8G8R8A8_UNORM, VK_FORMAT_A2B10G10R10_UNORM_PACK32}) {
        auto it = std::find_if(fmts.begin(), fmts.end(),
                               [pref](const VkSurfaceFormatKHR& f) { return f.format == pref; });
        if (it != fmts.end()) {
            chosen_fmt = *it;
            break;
        }
    }
    swap_fmt_ = chosen_fmt.format;
    render_fmt_ = swap_fmt_;
    swap_w_ = (caps.currentExtent.width != UINT32_MAX) ? caps.currentExtent.width : best_w;
    swap_h_ = (caps.currentExtent.height != UINT32_MAX) ? caps.currentExtent.height : best_h;

    uint32_t img_cnt = std::max(caps.minImageCount, 2u);
    if (caps.maxImageCount > 0) img_cnt = std::min(img_cnt, caps.maxImageCount);

    VkSurfaceTransformFlagBitsKHR pre_tf =
        (caps.supportedTransforms & VK_SURFACE_TRANSFORM_IDENTITY_BIT_KHR)
            ? VK_SURFACE_TRANSFORM_IDENTITY_BIT_KHR
            : caps.currentTransform;
    VkCompositeAlphaFlagBitsKHR comp_alpha = VK_COMPOSITE_ALPHA_OPAQUE_BIT_KHR;
    for (VkCompositeAlphaFlagBitsKHR ca : {VK_COMPOSITE_ALPHA_OPAQUE_BIT_KHR,
                                           VK_COMPOSITE_ALPHA_INHERIT_BIT_KHR,
                                           VK_COMPOSITE_ALPHA_PRE_MULTIPLIED_BIT_KHR,
                                           VK_COMPOSITE_ALPHA_POST_MULTIPLIED_BIT_KHR}) {
        if (caps.supportedCompositeAlpha & ca) {
            comp_alpha = ca;
            break;
        }
    }

    VkSwapchainCreateInfoKHR sci{};
    sci.sType = VK_STRUCTURE_TYPE_SWAPCHAIN_CREATE_INFO_KHR;
    sci.surface = surface_;
    sci.minImageCount = img_cnt;
    sci.imageFormat = chosen_fmt.format;
    sci.imageColorSpace = chosen_fmt.colorSpace;
    sci.imageExtent = {swap_w_, swap_h_};
    sci.imageArrayLayers = 1;
    sci.imageUsage = VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT;
    sci.imageSharingMode = VK_SHARING_MODE_EXCLUSIVE;
    sci.preTransform = pre_tf;
    sci.compositeAlpha = comp_alpha;
    sci.presentMode = VK_PRESENT_MODE_FIFO_KHR;
    sci.clipped = VK_TRUE;
    if (pfn_create_swapchain_(device_, &sci, nullptr, &swapchain_) != VK_SUCCESS) {
        DpLog("[pico_dp] InitOutput: vkCreateSwapchainKHR failed (%ux%u fmt=%d)\n",
              swap_w_, swap_h_, static_cast<int>(chosen_fmt.format));
        return false;
    }

    uint32_t sc_cnt = 0;
    if (pfn_get_swap_imgs_(device_, swapchain_, &sc_cnt, nullptr) != VK_SUCCESS || sc_cnt == 0) {
        return false;
    }
    swap_images_.resize(sc_cnt);
    if (pfn_get_swap_imgs_(device_, swapchain_, &sc_cnt, swap_images_.data()) != VK_SUCCESS) {
        return false;
    }
    const bool hw_vb_avail = (pfn_register_disp_event_ && pfn_wait_fences_ && pfn_destroy_fence_);
    DpLog("[pico_dp] InitOutput: swapchain ready %ux%u fmt=%d cs=%d req_imgs=%u actual_imgs=%u preTf=0x%x hw_vblank_api=%d\n",
          swap_w_, swap_h_, static_cast<int>(chosen_fmt.format),
          static_cast<int>(chosen_fmt.colorSpace), img_cnt, sc_cnt,
          static_cast<unsigned>(pre_tf), hw_vb_avail ? 1 : 0);

    if (!InitRenderResources(sc_cnt, VK_IMAGE_LAYOUT_PRESENT_SRC_KHR)) return false;

    VkSemaphoreCreateInfo semci{VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO, nullptr, 0};
    if (pfn_create_sem_(device_, &semci, nullptr, &acquire_sem_) != VK_SUCCESS) {
        return false;
    }
    render_done_sems_.resize(sc_cnt, VK_NULL_HANDLE);
    for (uint32_t i = 0; i < sc_cnt; ++i) {
        if (pfn_create_sem_(device_, &semci, nullptr, &render_done_sems_[i]) != VK_SUCCESS) {
            return false;
        }
    }
    {
        std::lock_guard<std::mutex> lk(vblank_mu_);
        active_display_ = display;
        vblank_reg_fails_ = 0;
        vblank_wait_err_logged_ = false;
    }
    vblank_closing_.store(false, std::memory_order_release);
    first_present_done_.store(false, std::memory_order_release);
    vblank_enabled_.store(hw_vb_avail, std::memory_order_release);
    return true;
}

inline std::vector<uint64_t> LinuxDpDirectOutput::VkRenderableModifiers(VkFormat fmt) {
    std::vector<uint64_t> out;
    if (!pfn_get_fmt_props2_) return out;
    VkDrmFormatModifierPropertiesListEXT ml{};
    ml.sType = VK_STRUCTURE_TYPE_DRM_FORMAT_MODIFIER_PROPERTIES_LIST_EXT;
    VkFormatProperties2 fp{};
    fp.sType = VK_STRUCTURE_TYPE_FORMAT_PROPERTIES_2;
    fp.pNext = &ml;
    pfn_get_fmt_props2_(phys_, fmt, &fp);
    if (ml.drmFormatModifierCount == 0) return out;
    std::vector<VkDrmFormatModifierPropertiesEXT> props(ml.drmFormatModifierCount);
    ml.pDrmFormatModifierProperties = props.data();
    pfn_get_fmt_props2_(phys_, fmt, &fp);
    for (uint32_t i = 0; i < ml.drmFormatModifierCount; ++i) {
        if (props[i].drmFormatModifierPlaneCount == 1 &&
            (props[i].drmFormatModifierTilingFeatures & VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT)) {
            out.push_back(props[i].drmFormatModifier);
        }
    }
    return out;
}

inline bool LinuxDpDirectOutput::CreateKmsLinearBuffer(VkFormat fmt, uint32_t fourcc, KmsBuf& kb) {
    VkImageCreateInfo ici{};
    ici.sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO;
    ici.flags = VK_IMAGE_CREATE_MUTABLE_FORMAT_BIT;
    ici.imageType = VK_IMAGE_TYPE_2D;
    ici.format = fmt;
    ici.extent = {swap_w_, swap_h_, 1};
    ici.mipLevels = 1;
    ici.arrayLayers = 1;
    ici.samples = VK_SAMPLE_COUNT_1_BIT;
    ici.tiling = VK_IMAGE_TILING_OPTIMAL;
    ici.usage = VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT;
    ici.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
    ici.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;
    if (pfn_create_image_(device_, &ici, nullptr, &kb.img) != VK_SUCCESS) return false;
    VkMemoryRequirements req{};
    pfn_get_img_reqs_(device_, kb.img, &req);
    uint32_t mtype = FindMemoryType(req.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    if (mtype == UINT32_MAX) return false;
    VkMemoryAllocateInfo mai{VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, nullptr, req.size, mtype};
    if (pfn_alloc_mem_(device_, &mai, nullptr, &kb.mem) != VK_SUCCESS ||
        pfn_bind_img_mem_(device_, kb.img, kb.mem, 0) != VK_SUCCESS) {
        return false;
    }

    uint64_t dumb_size = 0;
    if (!kms_.CreateDumbFb(swap_w_, swap_h_, fourcc, &kb.fb_id, &kb.gem_handle, &kb.pitch, &dumb_size,
                           &kb.dmabuf_fd)) {
        return false;
    }
    VkMemoryFdPropertiesKHR fdp{};
    fdp.sType = VK_STRUCTURE_TYPE_MEMORY_FD_PROPERTIES_KHR;
    VkResult r = pfn_get_mem_fd_props_
                     ? pfn_get_mem_fd_props_(device_, VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
                                             kb.dmabuf_fd, &fdp)
                     : VK_ERROR_FEATURE_NOT_PRESENT;
    if (r != VK_SUCCESS || fdp.memoryTypeBits == 0) {
        DpLog("[pico_dp] KMS: vkGetMemoryFdPropertiesKHR(dumb dma-buf) -> %d bits=0x%x\n", static_cast<int>(r),
              fdp.memoryTypeBits);
        return false;
    }
    VkExternalMemoryBufferCreateInfo ebci{};
    ebci.sType = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_BUFFER_CREATE_INFO;
    ebci.handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
    VkBufferCreateInfo bci{};
    bci.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO;
    bci.pNext = &ebci;
    bci.size = static_cast<VkDeviceSize>(kb.pitch) * swap_h_;
    bci.usage = VK_BUFFER_USAGE_TRANSFER_DST_BIT;
    bci.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
    if (pfn_create_buf_(device_, &bci, nullptr, &kb.lbuf) != VK_SUCCESS) return false;
    VkMemoryRequirements breq{};
    pfn_get_buf_reqs_(device_, kb.lbuf, &breq);
    // nvidia-drm puts dumb buffers in VRAM on a dGPU: prefer a DEVICE_LOCAL type for the import.
    const uint32_t bits = breq.memoryTypeBits & fdp.memoryTypeBits;
    uint32_t btype = FindMemoryType(bits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    if (btype == UINT32_MAX) btype = FindMemoryType(bits, 0);
    if (btype == UINT32_MAX) {
        DpLog("[pico_dp] KMS: no memory type for dumb import (buf=0x%x fd=0x%x)\n", breq.memoryTypeBits,
              fdp.memoryTypeBits);
        return false;
    }
    const int import_fd = ::dup(kb.dmabuf_fd);  // Vulkan owns it on success
    VkMemoryDedicatedAllocateInfo dai{};
    dai.sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO;
    dai.buffer = kb.lbuf;
    VkImportMemoryFdInfoKHR imp{};
    imp.sType = VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR;
    imp.pNext = &dai;
    imp.handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
    imp.fd = import_fd;
    VkMemoryAllocateInfo bmai{};
    bmai.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
    bmai.pNext = &imp;
    bmai.allocationSize = std::max<VkDeviceSize>(breq.size, dumb_size);
    bmai.memoryTypeIndex = btype;
    r = pfn_alloc_mem_(device_, &bmai, nullptr, &kb.lmem);
    if (r != VK_SUCCESS) {
        if (import_fd >= 0) ::close(import_fd);
        DpLog("[pico_dp] KMS: import dumb dma-buf (%llu bytes, type %u) -> %d\n",
              static_cast<unsigned long long>(bmai.allocationSize), btype, static_cast<int>(r));
        return false;
    }
    if (pfn_bind_buf_mem_(device_, kb.lbuf, kb.lmem, 0) != VK_SUCCESS) return false;
    const VkDeviceSize breq_size = dumb_size;
    (void)breq_size;
    DpLog("[pico_dp] KMS: dumb scanout buffer #%zu fb=%u %ux%u pitch=%u size=%llu memtype=%u\n",
          kms_bufs_.size(), kb.fb_id, swap_w_, swap_h_, kb.pitch, static_cast<unsigned long long>(dumb_size),
          btype);
    return true;
}

inline bool LinuxDpDirectOutput::CreateKmsBuffer(VkFormat fmt, uint32_t fourcc, const std::vector<uint64_t>& mods, KmsBuf& kb) {
    VkImageDrmFormatModifierListCreateInfoEXT mlci{};
    mlci.sType = VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_LIST_CREATE_INFO_EXT;
    mlci.drmFormatModifierCount = static_cast<uint32_t>(mods.size());
    mlci.pDrmFormatModifiers = mods.data();
    VkExternalMemoryImageCreateInfo emci{};
    emci.sType = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO;
    emci.pNext = &mlci;
    emci.handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
    VkImageCreateInfo ici{};
    ici.sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO;
    ici.pNext = &emci;
    ici.imageType = VK_IMAGE_TYPE_2D;
    ici.format = fmt;
    ici.extent = {swap_w_, kms_alloc_h_, 1};
    ici.mipLevels = 1;
    ici.arrayLayers = 1;
    ici.samples = VK_SAMPLE_COUNT_1_BIT;
    ici.tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT;
    ici.usage = VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT;
    ici.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
    ici.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;
    VkResult r = pfn_create_image_(device_, &ici, nullptr, &kb.img);
    if (r != VK_SUCCESS) {
        DpLog("[pico_dp] KMS: vkCreateImage(%ux%u fmt=%d, %zu modifiers) -> %d\n", swap_w_, swap_h_,
              static_cast<int>(fmt), mods.size(), static_cast<int>(r));
        return false;
    }
    VkMemoryRequirements req{};
    pfn_get_img_reqs_(device_, kb.img, &req);
    uint32_t mtype = FindMemoryType(req.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    if (mtype == UINT32_MAX) mtype = FindMemoryType(req.memoryTypeBits, 0);
    if (mtype == UINT32_MAX) return false;
    VkMemoryDedicatedAllocateInfo dai{};
    dai.sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO;
    dai.image = kb.img;
    VkExportMemoryAllocateInfo eai{};
    eai.sType = VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO;
    eai.pNext = &dai;
    eai.handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
    VkMemoryAllocateInfo mai{};
    mai.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
    mai.pNext = &eai;
    mai.allocationSize = req.size;
    mai.memoryTypeIndex = mtype;
    r = pfn_alloc_mem_(device_, &mai, nullptr, &kb.mem);
    if (r != VK_SUCCESS || pfn_bind_img_mem_(device_, kb.img, kb.mem, 0) != VK_SUCCESS) {
        DpLog("[pico_dp] KMS: allocate/bind %llu bytes -> %d\n",
              static_cast<unsigned long long>(req.size), static_cast<int>(r));
        return false;
    }
    VkImageDrmFormatModifierPropertiesEXT mp{};
    mp.sType = VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_PROPERTIES_EXT;
    if (pfn_get_img_mod_props_(device_, kb.img, &mp) != VK_SUCCESS) return false;
    VkImageSubresource sub{VK_IMAGE_ASPECT_MEMORY_PLANE_0_BIT_EXT, 0, 0};
    VkSubresourceLayout lay{};
    pfn_get_subres_layout_(device_, kb.img, &sub, &lay);
    VkMemoryGetFdInfoKHR gfi{};
    gfi.sType = VK_STRUCTURE_TYPE_MEMORY_GET_FD_INFO_KHR;
    gfi.memory = kb.mem;
    gfi.handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
    if (pfn_get_mem_fd_(device_, &gfi, &kb.dmabuf_fd) != VK_SUCCESS || kb.dmabuf_fd < 0) {
        DpLog("[pico_dp] KMS: vkGetMemoryFdKHR(DMA_BUF) failed\n");
        kb.dmabuf_fd = -1;
        return false;
    }
    if (!kms_.AddFb(kb.dmabuf_fd, swap_w_, kms_alloc_h_, fourcc, static_cast<uint32_t>(lay.rowPitch),
                    static_cast<uint32_t>(lay.offset), mp.drmFormatModifier, &kb.fb_id, &kb.gem_handle)) {
        return false;
    }
    {
        DpLog("[pico_dp] KMS: buffer #%zu fb=%u %ux%u (shown %ux%u) modifier=0x%llx pitch=%llu offset=%llu size=%llu\n",
              kms_bufs_.size(), kb.fb_id, swap_w_, kms_alloc_h_, swap_w_, swap_h_,
              static_cast<unsigned long long>(mp.drmFormatModifier),
              static_cast<unsigned long long>(lay.rowPitch), static_cast<unsigned long long>(lay.offset),
              static_cast<unsigned long long>(req.size));
    }
    return true;
}

inline bool LinuxDpDirectOutput::InitRenderResources(uint32_t sc_cnt, VkImageLayout final_layout) {
    // RenderPass with explicit incoming & outgoing external dependencies
    VkAttachmentDescription att{};
    att.format = render_fmt_;
    att.samples = VK_SAMPLE_COUNT_1_BIT;
    att.loadOp = VK_ATTACHMENT_LOAD_OP_DONT_CARE;
    att.storeOp = VK_ATTACHMENT_STORE_OP_STORE;
    att.stencilLoadOp = VK_ATTACHMENT_LOAD_OP_DONT_CARE;
    att.stencilStoreOp = VK_ATTACHMENT_STORE_OP_DONT_CARE;
    att.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;
    att.finalLayout = final_layout;

    VkAttachmentReference cref{0, VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL};
    VkSubpassDescription sub{};
    sub.pipelineBindPoint = VK_PIPELINE_BIND_POINT_GRAPHICS;
    sub.colorAttachmentCount = 1;
    sub.pColorAttachments = &cref;

    VkSubpassDependency deps[2]{};
    deps[0].srcSubpass = VK_SUBPASS_EXTERNAL;
    deps[0].dstSubpass = 0;
    deps[0].srcStageMask = VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT;
    deps[0].dstStageMask = VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT;
    deps[0].srcAccessMask = 0;
    deps[0].dstAccessMask = VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT;

    deps[1].srcSubpass = 0;
    deps[1].dstSubpass = VK_SUBPASS_EXTERNAL;
    deps[1].srcStageMask = VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT;
    deps[1].srcAccessMask = VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT;
    if (final_layout == VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL) {
        deps[1].dstStageMask = VK_PIPELINE_STAGE_TRANSFER_BIT;
        deps[1].dstAccessMask = VK_ACCESS_TRANSFER_READ_BIT;
    } else {
        deps[1].dstStageMask = VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT;
        deps[1].dstAccessMask = 0;
    }

    VkRenderPassCreateInfo rpci{};
    rpci.sType = VK_STRUCTURE_TYPE_RENDER_PASS_CREATE_INFO;
    rpci.attachmentCount = 1;
    rpci.pAttachments = &att;
    rpci.subpassCount = 1;
    rpci.pSubpasses = &sub;
    rpci.dependencyCount = 2;
    rpci.pDependencies = deps;
    if (pfn_create_rp_(device_, &rpci, nullptr, &render_pass_) != VK_SUCCESS) return false;

    swap_views_.resize(sc_cnt);
    framebuffers_.resize(sc_cnt);
    for (uint32_t i = 0; i < sc_cnt; ++i) {
        VkImageViewCreateInfo ivci{};
        ivci.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO;
        ivci.image = swap_images_[i];
        ivci.viewType = VK_IMAGE_VIEW_TYPE_2D;
        ivci.format = render_fmt_;
        ivci.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
        if (pfn_create_img_view_(device_, &ivci, nullptr, &swap_views_[i]) != VK_SUCCESS) {
            return false;
        }
        VkFramebufferCreateInfo fbci{};
        fbci.sType = VK_STRUCTURE_TYPE_FRAMEBUFFER_CREATE_INFO;
        fbci.renderPass = render_pass_;
        fbci.attachmentCount = 1;
        fbci.pAttachments = &swap_views_[i];
        fbci.width = swap_w_;
        fbci.height = swap_h_;
        fbci.layers = 1;
        if (pfn_create_fb_(device_, &fbci, nullptr, &framebuffers_[i]) != VK_SUCCESS) {
            return false;
        }
    }

    // Linear clamp sampler
    VkSamplerCreateInfo smci{};
    smci.sType = VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO;
    smci.magFilter = VK_FILTER_LINEAR;
    smci.minFilter = VK_FILTER_LINEAR;
    smci.addressModeU = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE;
    smci.addressModeV = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE;
    smci.addressModeW = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE;
    if (pfn_create_sampler_(device_, &smci, nullptr, &sampler_) != VK_SUCCESS) return false;

    // Metadata UBO (2 slots of 256 bytes: top rows + bottom rows)
    VkBufferCreateInfo bci{};
    bci.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO;
    bci.size = kUboSlotStride * 2 * kMaxKmsBufs;
    bci.usage = VK_BUFFER_USAGE_UNIFORM_BUFFER_BIT;
    bci.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
    if (pfn_create_buf_(device_, &bci, nullptr, &meta_ubo_buf_) != VK_SUCCESS) return false;

    VkMemoryRequirements req{};
    pfn_get_buf_reqs_(device_, meta_ubo_buf_, &req);
    uint32_t mtype = FindMemoryType(
        req.memoryTypeBits,
        VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
    if (mtype == UINT32_MAX) return false;
    VkMemoryAllocateInfo mai{VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, nullptr, req.size, mtype};
    if (pfn_alloc_mem_(device_, &mai, nullptr, &meta_ubo_mem_) != VK_SUCCESS ||
        pfn_bind_buf_mem_(device_, meta_ubo_buf_, meta_ubo_mem_, 0) != VK_SUCCESS ||
        pfn_map_mem_(device_, meta_ubo_mem_, 0, kUboSlotStride * 2 * kMaxKmsBufs, 0, &meta_ubo_mapped_) !=
            VK_SUCCESS) {
        return false;
    }

    // Descriptor set layouts + pool + sets
    VkDescriptorSetLayoutBinding b_pack{0, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, 1,
                                        VK_SHADER_STAGE_FRAGMENT_BIT, nullptr};
    VkDescriptorSetLayoutCreateInfo dsl_pack{
        VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO, nullptr, 0, 1, &b_pack};
    if (pfn_create_dsl_(device_, &dsl_pack, nullptr, &pack_dsl_) != VK_SUCCESS) return false;

    VkDescriptorSetLayoutBinding b_meta{0, VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER, 1,
                                        VK_SHADER_STAGE_FRAGMENT_BIT, nullptr};
    VkDescriptorSetLayoutCreateInfo dsl_meta{
        VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO, nullptr, 0, 1, &b_meta};
    if (pfn_create_dsl_(device_, &dsl_meta, nullptr, &meta_dsl_) != VK_SUCCESS) return false;

    constexpr uint32_t kPackSetsPerSlot = kMaxDpLayers * 2u * static_cast<uint32_t>(kDpDescPoolEntries);
    constexpr uint32_t kSetsPerSlot = kPackSetsPerSlot + 2u;
    VkDescriptorPoolSize psizes[2] = {
        {VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, kPackSetsPerSlot * kMaxKmsBufs},
        {VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER, 2u * kMaxKmsBufs},
    };
    VkDescriptorPoolCreateInfo dpci{
        VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO, nullptr, 0, kSetsPerSlot * kMaxKmsBufs, 2,
        psizes};
    if (pfn_create_desc_pool_(device_, &dpci, nullptr, &desc_pool_) != VK_SUCCESS) return false;

    for (uint32_t slot = 0; slot < kMaxKmsBufs; ++slot) {
        VkDescriptorSetLayout layouts_all[kSetsPerSlot]{};
        VkDescriptorSet sets_all[kSetsPerSlot]{};
        for (uint32_t i = 0; i < kPackSetsPerSlot; ++i) layouts_all[i] = pack_dsl_;
        layouts_all[kPackSetsPerSlot] = meta_dsl_;
        layouts_all[kPackSetsPerSlot + 1u] = meta_dsl_;
        VkDescriptorSetAllocateInfo dsai{
            VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO, nullptr, desc_pool_, kSetsPerSlot, layouts_all};
        if (pfn_alloc_desc_(device_, &dsai, sets_all) != VK_SUCCESS) return false;
        uint32_t cursor = 0;
        for (uint32_t li = 0; li < kMaxDpLayers; ++li) {
            for (size_t ei = 0; ei < kDpDescPoolEntries; ++ei) {
                pack_desc_l_[slot][li][ei] = sets_all[cursor++];
                pack_desc_r_[slot][li][ei] = sets_all[cursor++];
            }
            pack_desc_cache_l_[slot][li].ResetAll();
            pack_desc_cache_r_[slot][li].ResetAll();
        }
        meta_desc_top_[slot] = sets_all[kPackSetsPerSlot];
        meta_desc_bot_[slot] = sets_all[kPackSetsPerSlot + 1u];

        // Bind this slot's static UBO ranges to its top & bottom metadata descriptor sets
        const VkDeviceSize base = kUboSlotStride * 2u * slot;
        VkDescriptorBufferInfo bi_top{meta_ubo_buf_, base, sizeof(DpMetadataUbo)};
        VkDescriptorBufferInfo bi_bot{meta_ubo_buf_, base + kUboSlotStride, sizeof(DpMetadataUbo)};
        VkWriteDescriptorSet wmeta[2]{};
        wmeta[0].sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET;
        wmeta[0].dstSet = meta_desc_top_[slot];
        wmeta[0].dstBinding = 0;
        wmeta[0].descriptorCount = 1;
        wmeta[0].descriptorType = VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER;
        wmeta[0].pBufferInfo = &bi_top;
        wmeta[1] = wmeta[0];
        wmeta[1].dstSet = meta_desc_bot_[slot];
        wmeta[1].pBufferInfo = &bi_bot;
        pfn_update_desc_(device_, 2, wmeta, 0, nullptr);
    }

    // Pipeline layouts & Graphics pipelines
    VkPushConstantRange pcr{VK_SHADER_STAGE_FRAGMENT_BIT, 0, sizeof(DpPackPush)};
    VkPipelineLayoutCreateInfo pl_pack{
        VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO, nullptr, 0, 1, &pack_dsl_, 1, &pcr};
    if (pfn_create_pipe_layout_(device_, &pl_pack, nullptr, &pack_layout_) != VK_SUCCESS) {
        return false;
    }
    VkPushConstantRange meta_pcr{VK_SHADER_STAGE_FRAGMENT_BIT, 0, sizeof(float)};
    VkPipelineLayoutCreateInfo pl_meta{
        VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO, nullptr, 0, 1, &meta_dsl_, 1, &meta_pcr};
    if (pfn_create_pipe_layout_(device_, &pl_meta, nullptr, &meta_layout_) != VK_SUCCESS) {
        return false;
    }

    if (!CreateFullscreenPipeline(kDpPackFragSpv, sizeof(kDpPackFragSpv), pack_layout_, &pack_pipe_, false) ||
        !CreateFullscreenPipeline(kDpPackFragSpv, sizeof(kDpPackFragSpv), pack_layout_, &pack_blend_pipe_, true) ||
        !CreateFullscreenPipeline(kDpMetadataFragSpv, sizeof(kDpMetadataFragSpv), meta_layout_, &meta_pipe_, false)) {
        return false;
    }

    return true;
}

inline bool LinuxDpDirectOutput::CreateFullscreenPipeline(const uint32_t* frag_spv, size_t frag_bytes,
                              VkPipelineLayout layout, VkPipeline* out_pipe,
                              bool enable_blend) {
    VkShaderModuleCreateInfo vs_ci{VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO, nullptr, 0,
                                   sizeof(kDpFullscreenVertSpv), kDpFullscreenVertSpv};
    VkShaderModuleCreateInfo fs_ci{VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO, nullptr, 0,
                                   frag_bytes, frag_spv};
    VkShaderModule vs = VK_NULL_HANDLE, fs = VK_NULL_HANDLE;
    if (pfn_create_shader_(device_, &vs_ci, nullptr, &vs) != VK_SUCCESS ||
        pfn_create_shader_(device_, &fs_ci, nullptr, &fs) != VK_SUCCESS) {
        if (vs) pfn_destroy_shader_(device_, vs, nullptr);
        if (fs) pfn_destroy_shader_(device_, fs, nullptr);
        return false;
    }

    VkPipelineShaderStageCreateInfo stages[2]{};
    stages[0].sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO;
    stages[0].stage = VK_SHADER_STAGE_VERTEX_BIT;
    stages[0].module = vs;
    stages[0].pName = "main";
    stages[1].sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO;
    stages[1].stage = VK_SHADER_STAGE_FRAGMENT_BIT;
    stages[1].module = fs;
    stages[1].pName = "main";

    VkPipelineVertexInputStateCreateInfo vi{
        VK_STRUCTURE_TYPE_PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO};
    VkPipelineInputAssemblyStateCreateInfo ia{
        VK_STRUCTURE_TYPE_PIPELINE_INPUT_ASSEMBLY_STATE_CREATE_INFO, nullptr, 0,
        VK_PRIMITIVE_TOPOLOGY_TRIANGLE_LIST, VK_FALSE};
    VkPipelineViewportStateCreateInfo vp{
        VK_STRUCTURE_TYPE_PIPELINE_VIEWPORT_STATE_CREATE_INFO, nullptr, 0, 1, nullptr, 1, nullptr};
    VkPipelineRasterizationStateCreateInfo rs{
        VK_STRUCTURE_TYPE_PIPELINE_RASTERIZATION_STATE_CREATE_INFO};
    rs.polygonMode = VK_POLYGON_MODE_FILL;
    rs.cullMode = VK_CULL_MODE_NONE;
    rs.frontFace = VK_FRONT_FACE_COUNTER_CLOCKWISE;
    rs.lineWidth = 1.0f;
    VkPipelineMultisampleStateCreateInfo ms{
        VK_STRUCTURE_TYPE_PIPELINE_MULTISAMPLE_STATE_CREATE_INFO, nullptr, 0,
        VK_SAMPLE_COUNT_1_BIT};
    VkPipelineColorBlendAttachmentState cba{};
    cba.colorWriteMask = VK_COLOR_COMPONENT_R_BIT | VK_COLOR_COMPONENT_G_BIT |
                         VK_COLOR_COMPONENT_B_BIT | VK_COLOR_COMPONENT_A_BIT;
    if (enable_blend) {
        cba.blendEnable = VK_TRUE;
        cba.srcColorBlendFactor = VK_BLEND_FACTOR_SRC_ALPHA;
        cba.dstColorBlendFactor = VK_BLEND_FACTOR_ONE_MINUS_SRC_ALPHA;
        cba.colorBlendOp = VK_BLEND_OP_ADD;
        cba.srcAlphaBlendFactor = VK_BLEND_FACTOR_ONE;
        cba.dstAlphaBlendFactor = VK_BLEND_FACTOR_ONE_MINUS_SRC_ALPHA;
        cba.alphaBlendOp = VK_BLEND_OP_ADD;
    }
    VkPipelineColorBlendStateCreateInfo cb{
        VK_STRUCTURE_TYPE_PIPELINE_COLOR_BLEND_STATE_CREATE_INFO, nullptr, 0, VK_FALSE,
        VK_LOGIC_OP_COPY, 1, &cba};
    VkDynamicState dyn[2] = {VK_DYNAMIC_STATE_VIEWPORT, VK_DYNAMIC_STATE_SCISSOR};
    VkPipelineDynamicStateCreateInfo ds{
        VK_STRUCTURE_TYPE_PIPELINE_DYNAMIC_STATE_CREATE_INFO, nullptr, 0, 2, dyn};

    VkGraphicsPipelineCreateInfo gpci{VK_STRUCTURE_TYPE_GRAPHICS_PIPELINE_CREATE_INFO};
    gpci.stageCount = 2;
    gpci.pStages = stages;
    gpci.pVertexInputState = &vi;
    gpci.pInputAssemblyState = &ia;
    gpci.pViewportState = &vp;
    gpci.pRasterizationState = &rs;
    gpci.pMultisampleState = &ms;
    gpci.pColorBlendState = &cb;
    gpci.pDynamicState = &ds;
    gpci.layout = layout;
    gpci.renderPass = render_pass_;
    gpci.subpass = 0;

    VkResult r = pfn_create_gfx_pipes_(device_, VK_NULL_HANDLE, 1, &gpci, nullptr, out_pipe);
    pfn_destroy_shader_(device_, vs, nullptr);
    pfn_destroy_shader_(device_, fs, nullptr);
    return r == VK_SUCCESS;
}
