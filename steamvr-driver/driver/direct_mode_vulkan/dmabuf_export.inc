// Out-of-line LinuxDirectModeVulkan method definitions (dmabuf_export.inc).
// Included at the bottom of direct_mode_vulkan.inc inside the anonymous namespace.

void LinuxDirectModeVulkan::CloseDmabufSocketLocked() {
    if (dmabuf_sock_ >= 0) {
        ::close(dmabuf_sock_);
        dmabuf_sock_ = -1;
    }
    dmabuf_sent_init_ = false;
    dmabuf_slot_busy_[0] = false;
    dmabuf_slot_busy_[1] = false;
}

void LinuxDirectModeVulkan::DestroyDmabufExportLocked() {
    for (uint32_t i = 0; i < kDmabufSlots; ++i) {
        if (device_ && dmabuf_fence_inflight_[i] && dmabuf_fences_[i] && pfn_wait_fences_) {
            pfn_wait_fences_(device_, 1, &dmabuf_fences_[i], VK_TRUE, 200'000'000ULL);
        }
        dmabuf_fence_inflight_[i] = false;
        if (dmabuf_fds_[i] >= 0) {
            ::close(dmabuf_fds_[i]);
            dmabuf_fds_[i] = -1;
        }
        if (device_) {
            if (dmabuf_imgs_[i] && pfn_destroy_image_) {
                pfn_destroy_image_(device_, dmabuf_imgs_[i], nullptr);
            }
            if (dmabuf_nv12_bufs_[i] && pfn_destroy_buf_) {
                pfn_destroy_buf_(device_, dmabuf_nv12_bufs_[i], nullptr);
            }
            if (dmabuf_mems_[i] && pfn_free_mem_) {
                pfn_free_mem_(device_, dmabuf_mems_[i], nullptr);
            }
            if (dmabuf_sync_sems_[i] && pfn_destroy_sem_) {
                pfn_destroy_sem_(device_, dmabuf_sync_sems_[i], nullptr);
            }
            if (dmabuf_fences_[i] && pfn_destroy_fence_) {
                pfn_destroy_fence_(device_, dmabuf_fences_[i], nullptr);
            }
        }
        dmabuf_imgs_[i] = VK_NULL_HANDLE;
        dmabuf_nv12_bufs_[i] = VK_NULL_HANDLE;
        dmabuf_mems_[i] = VK_NULL_HANDLE;
        dmabuf_sync_sems_[i] = VK_NULL_HANDLE;
        dmabuf_fences_[i] = VK_NULL_HANDLE;
        dmabuf_cmd_bufs_[i] = VK_NULL_HANDLE;
        dmabuf_nv12_owned_[i] = false;
        dmabuf_strides_[i] = 0;
        dmabuf_sizes_[i] = 0;
        dmabuf_slot_busy_[i] = false;
    }
    dmabuf_w_ = 0;
    dmabuf_h_ = 0;
    dmabuf_fourcc_ = 0;
    dmabuf_flags_ = 0;
    dmabuf_vk_fmt_ = VK_FORMAT_UNDEFINED;
    dmabuf_sent_init_ = false;
    InvalidateFusedDescriptorsLocked();
}

uint32_t LinuxDirectModeVulkan::FindDmabufMemoryType(uint32_t type_bits) const {
    static const bool force_same_gpu = [] {
        const char* v = std::getenv("PICO_VR_DMABUF_SAME_GPU");
        return v && std::strcmp(v, "1") == 0;
    }();
    const bool prefer_vram = force_same_gpu || phys_vendor_id_ == 0x8086u;
    uint32_t mt = UINT32_MAX;
    if (prefer_vram) {
        mt = FindMemoryType(type_bits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
        if (mt == UINT32_MAX) mt = FindMemoryType(type_bits, VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
    } else {
        mt = FindMemoryType(type_bits, VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
        if (mt == UINT32_MAX) mt = FindMemoryType(type_bits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    }
    if (mt == UINT32_MAX) mt = FindMemoryType(type_bits, 0);
    return mt;
}

void LinuxDirectModeVulkan::EnsureDmabufSyncObjectsLocked() {
    static const bool env_sync_fd = [] {
        const char* v = std::getenv("PICO_VR_DMABUF_SYNC_FD");
        return !v || std::strcmp(v, "0") != 0;
    }();
    if (!env_sync_fd || !pfn_create_sem_ || !pfn_get_sem_fd_ || !pfn_create_fence_ || !pfn_alloc_cmd_buf_ || !cmd_pool_) return;
    for (uint32_t i = 0; i < kDmabufSlots; ++i) {
        if (!dmabuf_sync_sems_[i]) {
            VkExportSemaphoreCreateInfo ext{VK_STRUCTURE_TYPE_EXPORT_SEMAPHORE_CREATE_INFO};
            ext.handleTypes = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT;
            VkSemaphoreCreateInfo sci{VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO};
            sci.pNext = &ext;
            if (pfn_create_sem_(device_, &sci, nullptr, &dmabuf_sync_sems_[i]) != VK_SUCCESS) {
                dmabuf_sync_sems_[i] = VK_NULL_HANDLE;
            }
        }
        if (!dmabuf_fences_[i]) {
            VkFenceCreateInfo fci{VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};
            if (pfn_create_fence_(device_, &fci, nullptr, &dmabuf_fences_[i]) != VK_SUCCESS) {
                dmabuf_fences_[i] = VK_NULL_HANDLE;
            }
        }
        if (!dmabuf_cmd_bufs_[i]) {
            VkCommandBufferAllocateInfo cbai{VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO};
            cbai.commandPool = cmd_pool_;
            cbai.level = VK_COMMAND_BUFFER_LEVEL_PRIMARY;
            cbai.commandBufferCount = 1;
            if (pfn_alloc_cmd_buf_(device_, &cbai, &dmabuf_cmd_bufs_[i]) != VK_SUCCESS) {
                dmabuf_cmd_bufs_[i] = VK_NULL_HANDLE;
            }
        }
    }
}

bool LinuxDirectModeVulkan::EnsureDmabufNv12ExportLocked(uint32_t eye_w, uint32_t eye_h) {
    const auto layout = pico_nv12::MakeStereoLayout(eye_w, eye_h);
    if (!layout) return false;
    const uint32_t total_w = eye_w * 2u;
    if (dmabuf_nv12_bufs_[0] && dmabuf_nv12_bufs_[1] && dmabuf_fds_[0] >= 0 && dmabuf_fds_[1] >= 0 &&
        dmabuf_w_ == total_w && dmabuf_h_ == eye_h && dmabuf_fourcc_ == kDrmFormatNv12) {
        return true;
    }
    if (!has_dmabuf_ext_ || !pfn_get_mem_fd_ || !pfn_create_buf_ || !pfn_get_buf_mem_reqs_ ||
        !pfn_alloc_mem_ || !pfn_bind_buf_mem_) {
        return false;
    }
    DestroyDmabufExportLocked();
    ++dmabuf_gen_;
    if (dmabuf_gen_ == 0) ++dmabuf_gen_;
    for (uint32_t i = 0; i < kDmabufSlots; ++i) {
        VkExternalMemoryBufferCreateInfo embci{VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_BUFFER_CREATE_INFO};
        embci.handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
        VkBufferCreateInfo bci{VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO};
        bci.pNext = &embci;
        bci.size = layout.bytes;
        bci.usage = VK_BUFFER_USAGE_STORAGE_BUFFER_BIT;
        bci.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
        if (pfn_create_buf_(device_, &bci, nullptr, &dmabuf_nv12_bufs_[i]) != VK_SUCCESS) {
            DestroyDmabufExportLocked();
            return false;
        }
        VkMemoryRequirements req{};
        pfn_get_buf_mem_reqs_(device_, dmabuf_nv12_bufs_[i], &req);
        const uint32_t mt = FindDmabufMemoryType(req.memoryTypeBits);
        if (mt == UINT32_MAX || req.size > UINT32_MAX) {
            DestroyDmabufExportLocked();
            return false;
        }
        VkMemoryDedicatedAllocateInfo dai{VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO};
        dai.buffer = dmabuf_nv12_bufs_[i];
        VkExportMemoryAllocateInfo eai{VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO};
        eai.pNext = &dai;
        eai.handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
        VkMemoryAllocateInfo mai{VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO};
        mai.pNext = &eai;
        mai.allocationSize = req.size;
        mai.memoryTypeIndex = mt;
        if (pfn_alloc_mem_(device_, &mai, nullptr, &dmabuf_mems_[i]) != VK_SUCCESS ||
            pfn_bind_buf_mem_(device_, dmabuf_nv12_bufs_[i], dmabuf_mems_[i], 0) != VK_SUCCESS) {
            DestroyDmabufExportLocked();
            return false;
        }
        VkMemoryGetFdInfoKHR gfi{VK_STRUCTURE_TYPE_MEMORY_GET_FD_INFO_KHR};
        gfi.memory = dmabuf_mems_[i];
        gfi.handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
        int fd = -1;
        if (pfn_get_mem_fd_(device_, &gfi, &fd) != VK_SUCCESS || fd < 0) {
            DestroyDmabufExportLocked();
            return false;
        }
        dmabuf_fds_[i] = fd;
        dmabuf_strides_[i] = layout.pitch;
        dmabuf_sizes_[i] = static_cast<uint32_t>(req.size);
    }
    EnsureDmabufSyncObjectsLocked();
    dmabuf_w_ = total_w;
    dmabuf_h_ = eye_h;
    dmabuf_fourcc_ = kDrmFormatNv12;
    dmabuf_flags_ = kDmabufInitFlagStackedNv12 | ((dmabuf_sync_sems_[0] && dmabuf_sync_sems_[1]) ? kDmabufInitFlagSyncFd : 0u);
    dmabuf_sent_init_ = false;
    if (auto* log = vr::VRDriverLog()) {
        char msg[192];
        std::snprintf(msg, sizeof(msg),
                      "[pico_linux] Allocated stacked NV12 DMA-BUF export: 2x %ux%u pitch=%u sync_fd=%d gen=%u\n",
                      eye_w, eye_h, layout.pitch, (dmabuf_flags_ & kDmabufInitFlagSyncFd) ? 1 : 0, dmabuf_gen_);
        log->Log(msg);
    }
    return true;
}

bool LinuxDirectModeVulkan::TryConnectDmabufSocketLocked() {
    if (dmabuf_sock_ >= 0) return true;
    if (dmabuf_vk_unsupported_ || dmabuf_rejected_) return false;
    const auto now = std::chrono::steady_clock::now();
    if (now - dmabuf_last_connect_try_ < std::chrono::milliseconds(250)) return false;
    dmabuf_last_connect_try_ = now;
    const std::string path = GetDmabufSocketPath();
    struct sockaddr_un addr{};
    if (path.empty() || path.size() >= sizeof(addr.sun_path)) return false;
    const int fd = ::socket(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    if (fd < 0) return false;
    addr.sun_family = AF_UNIX;
    std::memcpy(addr.sun_path, path.c_str(), path.size() + 1);
    if (::connect(fd, reinterpret_cast<const struct sockaddr*>(&addr), sizeof(addr)) != 0) {
        ::close(fd);
        return false;
    }
    dmabuf_sock_ = fd;
    dmabuf_sent_init_ = false;
    dmabuf_slot_busy_[0] = false;
    dmabuf_slot_busy_[1] = false;
    if (auto* log = vr::VRDriverLog()) {
        log->Log("[pico_linux] Connected to vr-dmabuf.sock for zero-copy QSV VR\n");
    }
    return true;
}

bool LinuxDirectModeVulkan::DrainDmabufAcksLocked() {
    if (dmabuf_sock_ < 0) return false;
    for (;;) {
        DmabufAckPacket ack{};
        const ssize_t n = ::recv(dmabuf_sock_, &ack, sizeof(ack), MSG_DONTWAIT);
        if (n < 0) {
            if (errno == EAGAIN || errno == EWOULDBLOCK) break;
            if (errno == EINTR) continue;
            CloseDmabufSocketLocked();
            return false;
        }
        if (n == 0) {
            CloseDmabufSocketLocked();
            return false;
        }
        if (n == static_cast<ssize_t>(sizeof(ack)) && ack.magic == kDmabufAckMagic) {
            if (ack.status != 0) {
                if (auto* log = vr::VRDriverLog()) {
                    log->Log("[pico_linux] Consumer rejected DMA-BUF import; falling back to SHM\n");
                }
                dmabuf_rejected_ = true;
                CloseDmabufSocketLocked();
                return false;
            }
            if (ack.generation == dmabuf_gen_ && ack.slot < kDmabufSlots) {
                dmabuf_slot_busy_[ack.slot] = false;
            }
        }
    }
    return dmabuf_sock_ >= 0;
}

bool LinuxDirectModeVulkan::EnsureDmabufExportLocked(uint32_t w, uint32_t h, bool is_bgra) {
    const uint32_t fourcc = is_bgra ? DRM_FORMAT_ARGB8888 : DRM_FORMAT_ABGR8888;
    if (dmabuf_imgs_[0] && dmabuf_imgs_[1] && dmabuf_fds_[0] >= 0 && dmabuf_fds_[1] >= 0 &&
        dmabuf_w_ == w && dmabuf_h_ == h && dmabuf_fourcc_ == fourcc) {
        return true;
    }
    if (!has_dmabuf_ext_ || !pfn_get_mem_fd_ || !pfn_cmd_copy_img_ ||
        !pfn_get_img_subres_layout_ || !pfn_create_image_ || !pfn_get_img_mem_reqs_ ||
        !pfn_alloc_mem_ || !pfn_bind_img_mem_) {
        dmabuf_vk_unsupported_ = true;
        return false;
    }
    DestroyDmabufExportLocked();
    ++dmabuf_gen_;
    if (dmabuf_gen_ == 0) ++dmabuf_gen_;

    const uint64_t linear_mod = DRM_FORMAT_MOD_LINEAR;
    const VkFormat candidates[2] = {
        is_bgra ? VK_FORMAT_B8G8R8A8_SRGB : VK_FORMAT_R8G8B8A8_SRGB,
        is_bgra ? VK_FORMAT_B8G8R8A8_UNORM : VK_FORMAT_R8G8B8A8_UNORM,
    };
    VkFormat chosen_fmt = VK_FORMAT_UNDEFINED;

    for (uint32_t i = 0; i < kDmabufSlots; ++i) {
        VkImage img = VK_NULL_HANDLE;
        if (i == 0) {
            for (VkFormat fmt : candidates) {
                VkImageDrmFormatModifierListCreateInfoEXT mlci{};
                mlci.sType = VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_LIST_CREATE_INFO_EXT;
                mlci.drmFormatModifierCount = 1;
                mlci.pDrmFormatModifiers = &linear_mod;
                VkExternalMemoryImageCreateInfo emci{};
                emci.sType = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO;
                emci.pNext = &mlci;
                emci.handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
                VkImageCreateInfo ici{};
                ici.sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO;
                ici.pNext = &emci;
                ici.imageType = VK_IMAGE_TYPE_2D;
                ici.format = fmt;
                ici.extent = {w, h, 1};
                ici.mipLevels = 1;
                ici.arrayLayers = 1;
                ici.samples = VK_SAMPLE_COUNT_1_BIT;
                ici.tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT;
                ici.usage = VK_IMAGE_USAGE_TRANSFER_DST_BIT;
                ici.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
                ici.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;
                if (pfn_create_image_(device_, &ici, nullptr, &img) == VK_SUCCESS) {
                    chosen_fmt = fmt;
                    break;
                }
            }
        } else {
            VkImageDrmFormatModifierListCreateInfoEXT mlci{};
            mlci.sType = VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_LIST_CREATE_INFO_EXT;
            mlci.drmFormatModifierCount = 1;
            mlci.pDrmFormatModifiers = &linear_mod;
            VkExternalMemoryImageCreateInfo emci{};
            emci.sType = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO;
            emci.pNext = &mlci;
            emci.handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
            VkImageCreateInfo ici{};
            ici.sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO;
            ici.pNext = &emci;
            ici.imageType = VK_IMAGE_TYPE_2D;
            ici.format = chosen_fmt;
            ici.extent = {w, h, 1};
            ici.mipLevels = 1;
            ici.arrayLayers = 1;
            ici.samples = VK_SAMPLE_COUNT_1_BIT;
            ici.tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT;
            ici.usage = VK_IMAGE_USAGE_TRANSFER_DST_BIT;
            ici.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
            ici.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;
            if (pfn_create_image_(device_, &ici, nullptr, &img) != VK_SUCCESS) {
                img = VK_NULL_HANDLE;
            }
        }
        if (!img) {
            DestroyDmabufExportLocked();
            dmabuf_vk_unsupported_ = true;
            return false;
        }
        dmabuf_imgs_[i] = img;

        VkMemoryRequirements req{};
        pfn_get_img_mem_reqs_(device_, img, &req);
        // Prefer DEVICE_LOCAL on same-GPU (e.g. single Intel/AMD), coherent sysmem for cross-GPU PRIME.
        uint32_t mt = FindDmabufMemoryType(req.memoryTypeBits);
        if (mt == UINT32_MAX || req.size > UINT32_MAX) {
            DestroyDmabufExportLocked();
            dmabuf_vk_unsupported_ = true;
            return false;
        }
        VkMemoryDedicatedAllocateInfo dai{};
        dai.sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO;
        dai.image = img;
        VkExportMemoryAllocateInfo eai{};
        eai.sType = VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO;
        eai.pNext = &dai;
        eai.handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
        VkMemoryAllocateInfo mai{};
        mai.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
        mai.pNext = &eai;
        mai.allocationSize = req.size;
        mai.memoryTypeIndex = mt;
        if (pfn_alloc_mem_(device_, &mai, nullptr, &dmabuf_mems_[i]) != VK_SUCCESS ||
            pfn_bind_img_mem_(device_, img, dmabuf_mems_[i], 0) != VK_SUCCESS) {
            DestroyDmabufExportLocked();
            dmabuf_vk_unsupported_ = true;
            return false;
        }
        VkImageSubresource sub{VK_IMAGE_ASPECT_MEMORY_PLANE_0_BIT_EXT, 0, 0};
        VkSubresourceLayout lay{};
        pfn_get_img_subres_layout_(device_, img, &sub, &lay);
        if (lay.offset != 0 || lay.rowPitch < static_cast<VkDeviceSize>(w) * 4u ||
            lay.rowPitch > UINT32_MAX) {
            DestroyDmabufExportLocked();
            dmabuf_vk_unsupported_ = true;
            return false;
        }
        VkMemoryGetFdInfoKHR gfi{};
        gfi.sType = VK_STRUCTURE_TYPE_MEMORY_GET_FD_INFO_KHR;
        gfi.memory = dmabuf_mems_[i];
        gfi.handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
        int fd = -1;
        if (pfn_get_mem_fd_(device_, &gfi, &fd) != VK_SUCCESS || fd < 0) {
            DestroyDmabufExportLocked();
            dmabuf_vk_unsupported_ = true;
            return false;
        }
        dmabuf_fds_[i] = fd;
        dmabuf_strides_[i] = static_cast<uint32_t>(lay.rowPitch);
        dmabuf_sizes_[i] = static_cast<uint32_t>(req.size);
    }
    EnsureDmabufSyncObjectsLocked();
    dmabuf_w_ = w;
    dmabuf_h_ = h;
    dmabuf_fourcc_ = fourcc;
    dmabuf_flags_ = (dmabuf_sync_sems_[0] && dmabuf_sync_sems_[1]) ? kDmabufInitFlagSyncFd : 0u;
    dmabuf_vk_fmt_ = chosen_fmt;
    dmabuf_sent_init_ = false;
    if (auto* log = vr::VRDriverLog()) {
        char msg[192];
        std::snprintf(msg, sizeof(msg),
                      "[pico_linux] Allocated DMA-BUF stereo export: %ux%u fmt=%d fourcc=0x%x pitch=%u gen=%u\n",
                      w, h, static_cast<int>(chosen_fmt), fourcc, dmabuf_strides_[0], dmabuf_gen_);
        log->Log(msg);
    }
    return true;
}

bool LinuxDirectModeVulkan::SendDmabufInitLocked() {
    if (dmabuf_sock_ < 0 || dmabuf_fds_[0] < 0 || dmabuf_fds_[1] < 0) return false;
    DmabufInitPacket pkt{};
    pkt.magic = kDmabufInitMagic;
    pkt.version = kDmabufProtocolVersion;
    pkt.generation = dmabuf_gen_;
    pkt.slot_count = kDmabufSlots;
    pkt.width = dmabuf_w_;
    pkt.height = dmabuf_h_;
    pkt.drm_fourcc = dmabuf_fourcc_;
    pkt.pad = dmabuf_flags_;
    pkt.modifier = DRM_FORMAT_MOD_LINEAR;
    pkt.strides[0] = dmabuf_strides_[0];
    pkt.strides[1] = dmabuf_strides_[1];
    pkt.sizes[0] = dmabuf_sizes_[0];
    pkt.sizes[1] = dmabuf_sizes_[1];
    struct iovec iov{};
    iov.iov_base = &pkt;
    iov.iov_len = sizeof(pkt);
    alignas(struct cmsghdr) char cmsg_buf[CMSG_SPACE(sizeof(int) * kDmabufSlots)]{};
    struct msghdr msg{};
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_buf;
    msg.msg_controllen = sizeof(cmsg_buf);
    struct cmsghdr* cmsg = CMSG_FIRSTHDR(&msg);
    cmsg->cmsg_level = SOL_SOCKET;
    cmsg->cmsg_type = SCM_RIGHTS;
    cmsg->cmsg_len = CMSG_LEN(sizeof(int) * kDmabufSlots);
    std::memcpy(CMSG_DATA(cmsg), dmabuf_fds_, sizeof(int) * kDmabufSlots);
    if (::sendmsg(dmabuf_sock_, &msg, MSG_NOSIGNAL) != static_cast<ssize_t>(sizeof(pkt))) {
        CloseDmabufSocketLocked();
        return false;
    }
    dmabuf_sent_init_ = true;
    dmabuf_slot_busy_[0] = false;
    dmabuf_slot_busy_[1] = false;
    return true;
}
